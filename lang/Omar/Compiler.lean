import Lean
import Omar.Backends
import Omar.Mutation

open Lean

namespace Omar

inductive Token where
  | word : String -> Token
  | nat : Nat -> Token
  /-- A number with a unit attached, already reduced to nanoseconds. Lexed as
      one token so `after 3ns` cannot be confused with `after 3` followed by a
      declaration that happens to start with a word. -/
  | duration : Nat -> Token
  | text : String -> Token
  /-- A `{= ... =}` body, captured as raw source. Rust is lexed by rustc, not
      here, so nothing inside is interpreted. -/
  | code : String -> Token
  /-- A `{=bash ... =}` block: a shell script, kept verbatim but for the
      indentation its lines share. Only a task's `check` and a team's `setup`
      take one. -/
  | shell : String -> Token
  | annotation : Option String -> Option String -> Token
  | sym : String -> Token
  deriving Repr, BEq

/-- Nanoseconds per unit. All time in the language is physical, so a bare
    number says nothing about its magnitude: `3` could be three nanoseconds or
    three hours, and only the unit tells them apart. -/
def durationScale (unit : String) : Except String Nat :=
  match unit with
  | "ns" => pure 1
  | "us" => pure 1000
  | "ms" => pure 1000000
  | "s" | "sec" => pure 1000000000
  | "min" => pure 60000000000
  | "h" | "hr" => pure 3600000000000
  -- 'm' and 'ms' differ by one character and five orders of magnitude, and a
  -- delay that is 60000x wrong fails silently.
  | "m" => throw "'m' is ambiguous: write 'min' for minutes or 'ms' for milliseconds"
  | other => throw s!"unknown duration unit '{other}'; use ns, us, ms, s, sec, min, h, or hr"

private def isWordStart (c : Char) : Bool := c.isAlpha || c == '_'
private def isWordRest (c : Char) : Bool := c.isAlphanum || c == '_'

private def takeWhile (p : Char -> Bool) : List Char -> List Char × List Char
  | [] => ([], [])
  | c :: cs =>
      if p c then
        let (head, tail) := takeWhile p cs
        (c :: head, tail)
      else
        ([], c :: cs)

private partial def skipBlockComment : Nat -> List Char -> Except String (List Char)
  | _, [] => throw "unterminated block comment"
  | depth, '/' :: '*' :: rest => skipBlockComment (depth + 1) rest
  | 1, '*' :: '/' :: rest => pure rest
  | depth, '*' :: '/' :: rest => skipBlockComment (depth - 1) rest
  | depth, _ :: rest => skipBlockComment depth rest

private partial def readText (acc : List Char) : List Char -> Except String (String × List Char)
  | [] => throw "unterminated prompt string"
  | '\\' :: '"' :: rest => readText ('"' :: acc) rest
  | '\\' :: '\\' :: rest => readText ('\\' :: acc) rest
  | '"' :: rest => pure (String.ofList acc.reverse, rest)
  | c :: rest => readText (c :: acc) rest

/-- `"""…"""`, read verbatim up to the closing three quotes: no escapes, so a
    lone `"` needs none. -/
private partial def readBlockText (acc : List Char) : List Char -> Except String (String × List Char)
  | [] => throw "unterminated \"\"\" string"
  | '"' :: '"' :: '"' :: rest => pure (String.ofList acc.reverse, rest)
  | c :: rest => readBlockText (c :: acc) rest

/-- A block string as the program means it, not as it is indented: a line
    break straight after the opening quotes and the blank line before the
    closing ones are dropped, and so is the indentation every other line
    shares, so the text can sit indented with the code around it. -/
def dedent (raw : String) : String :=
  let blank (line : List Char) : Bool := line.all Char.isWhitespace
  let lines := (raw.toList.splitOn '\n').map fun line =>
    (line.reverse.dropWhile (· == '\r')).reverse
  let lines := match lines with
    | first :: rest => if blank first then rest else first :: rest
    | [] => []
  let lines := match lines.reverse with
    | last :: rest => if blank last then rest.reverse else lines
    | [] => []
  let indent (line : List Char) : Nat := (line.takeWhile (fun c => c == ' ' || c == '\t')).length
  let common := ((lines.filter (!blank ·)).map indent).foldl
    (fun acc n => some (match acc with | some m => min m n | none => n)) none
  let common := common.getD 0
  String.intercalate "\n" (lines.map fun line =>
    if blank line then "" else String.ofList (line.drop common))

/-- The `#` count opening a raw string after `r`, and what follows the quote. -/
private def rawOpen : List Char -> Option (Nat × List Char)
  | '"' :: rest => some (0, rest)
  | cs =>
      let (hashes, tail) := takeWhile (· == '#') cs
      match tail with
      | '"' :: rest => if hashes.isEmpty then none else some (hashes.length, rest)
      | _ => none

/-- Whether the character just taken continues a word, so an `r` after it opens
    no raw string: `var"x"` is not one, `r"x"` is. -/
private def wordBefore : List Char -> Bool
  | c :: _ => isWordRest c
  | [] => false

mutual

/-- Raw source up to the `=}` that closes the body, accumulated reversed.

    Rust is lexed by rustc and not here, but the terminator still has to be
    found, and a `=}` inside a string or a comment closes nothing. So exactly
    enough Rust is recognised to step over those: string, raw string and
    character literals, and line and block comments. A lifetime opens like a
    character literal and closes nothing, so only a literal that closes within
    its own two or three characters is taken for one. -/
private partial def readCode (acc : List Char) :
    List Char -> Except String (String × List Char)
  | [] => throw "unterminated code block"
  | '=' :: '}' :: rest => pure (String.ofList acc.reverse, rest)
  | '/' :: '/' :: rest => readLineComment ('/' :: '/' :: acc) rest
  | '/' :: '*' :: rest => readBlockComment 1 ('*' :: '/' :: acc) rest
  | '"' :: rest => readString ('"' :: acc) rest
  | '\'' :: '\\' :: rest => readCharLiteral ('\\' :: '\'' :: acc) rest
  | '\'' :: c :: '\'' :: rest =>
      readCode ('\'' :: c :: '\'' :: acc) rest
  -- `r"..."`, and the byte and C string forms that wear a prefix before it.
  | 'b' :: 'r' :: rest =>
      match (if wordBefore acc then none else rawOpen rest) with
      | some (hashes, tail) =>
          readRawString hashes ('"' :: (List.replicate hashes '#' ++ ('r' :: 'b' :: acc))) tail
      | none => readCode ('b' :: acc) ('r' :: rest)
  | 'c' :: 'r' :: rest =>
      match (if wordBefore acc then none else rawOpen rest) with
      | some (hashes, tail) =>
          readRawString hashes ('"' :: (List.replicate hashes '#' ++ ('r' :: 'c' :: acc))) tail
      | none => readCode ('c' :: acc) ('r' :: rest)
  | 'r' :: rest =>
      match (if wordBefore acc then none else rawOpen rest) with
      | some (hashes, tail) =>
          readRawString hashes ('"' :: (List.replicate hashes '#' ++ ('r' :: acc))) tail
      | none => readCode ('r' :: acc) rest
  | c :: rest => readCode (c :: acc) rest

/-- A shell block, read verbatim up to the first `=}`: shell has no Rust
    strings or comments, and `//` in a URL starts none. -/
private partial def readShell (acc : List Char) : List Char -> Except String (String × List Char)
  | [] => throw "unterminated code block"
  | '=' :: '}' :: rest => pure (String.ofList acc.reverse, rest)
  | c :: rest => readShell (c :: acc) rest

private partial def readLineComment (acc : List Char) :
    List Char -> Except String (String × List Char)
  | [] => throw "unterminated code block"
  | '\n' :: rest => readCode ('\n' :: acc) rest
  | c :: rest => readLineComment (c :: acc) rest

private partial def readBlockComment (depth : Nat) (acc : List Char) :
    List Char -> Except String (String × List Char)
  | [] => throw "unterminated code block"
  | '/' :: '*' :: rest => readBlockComment (depth + 1) ('*' :: '/' :: acc) rest
  | '*' :: '/' :: rest =>
      if depth == 1 then readCode ('/' :: '*' :: acc) rest
      else readBlockComment (depth - 1) ('/' :: '*' :: acc) rest
  | c :: rest => readBlockComment depth (c :: acc) rest

private partial def readString (acc : List Char) :
    List Char -> Except String (String × List Char)
  | [] => throw "unterminated code block"
  | '\\' :: c :: rest => readString (c :: '\\' :: acc) rest
  | '"' :: rest => readCode ('"' :: acc) rest
  | c :: rest => readString (c :: acc) rest

/-- A raw string has no escapes, so only the matching `"###` ends it. -/
private partial def readRawString (hashes : Nat) (acc : List Char) :
    List Char -> Except String (String × List Char)
  | [] => throw "unterminated code block"
  | '"' :: rest =>
      let (closing, tail) := takeWhile (· == '#') rest
      if closing.length >= hashes then
        readCode (List.replicate hashes '#' ++ ('"' :: acc))
          (List.replicate (closing.length - hashes) '#' ++ tail)
      else readRawString hashes (closing.reverse ++ ('"' :: acc)) tail
  | c :: rest => readRawString hashes (c :: acc) rest

private partial def readCharLiteral (acc : List Char) :
    List Char -> Except String (String × List Char)
  | [] => throw "unterminated code block"
  | '\'' :: rest => readCode ('\'' :: acc) rest
  | c :: rest => readCharLiteral (c :: acc) rest

end

/-- Read consecutive line comments, retaining the boundary after the block. -/
private partial def commentBlock (rest : List Char) (lines : Array String := #[]) :
    Array String × List Char := Id.run do
  let (line, tail) := takeWhile (· != '\n') rest
  let lines := lines.push (String.ofList line).trimAscii.toString
  let (_, next) := takeWhile (fun c => c == ' ' || c == '\t' || c == '\r') (tail.drop 1)
  match next with
  | '/' :: '/' :: more => return commentBlock more lines
  | _ => return (lines, next)

private def annotationFields (lines : Array String) : Except String (Option String × Option String) := do
  let mut title : Option String := none
  let mut description : Option String := none
  let mut continuing := false
  for line in lines do
    if line.startsWith "@" then
      let (tag, rest) := takeWhile (fun c => !c.isWhitespace) line.toList
      let value := (String.ofList rest).trimAscii.toString
      continuing := false
      match String.ofList tag with
      | "@title" =>
        if title.isSome || value.isEmpty || value.length > 80 then
          throw "expected one @title with 1–80 characters"
        title := some value
      | "@desc" =>
        if description.isSome then throw "duplicate @desc"
        description := some value
        continuing := true
      | other => throw s!"unknown documentation tag '{other}'"
    else if continuing then
      description := some ((description.getD "" ++ " " ++ line).trimAscii.toString)
  if let some value := description then
    if value.isEmpty || value.length > 1200 then throw "expected 1–1200 characters in @desc"
  return (title, description)

private partial def lexChars : List Char -> Except String (List Token)
  | [] => pure []
  | '/' :: '/' :: rest => do
      let (lines, tail) := commentBlock rest
      let (title, description) ← annotationFields lines
      let tokens ← lexChars tail
      if title.isNone && description.isNone then return tokens
      let (keyword, _) := takeWhile isWordRest tail
      if ["task", "reaction", "physical"].contains (String.ofList keyword) then
        return Token.annotation title description :: tokens
      dbg_trace "warning: documentation annotation is not followed by a task, reaction or physical action"
      return tokens
  | '/' :: '*' :: rest => do
      lexChars (← skipBlockComment 1 rest)
  | '-' :: '>' :: rest => do
      pure (Token.sym "->" :: (← lexChars rest))
  -- `bash` or `rust` may follow `{=` with no space, then a space or line
  -- break, as a Markdown fence names its language. Anything else after `{=` is
  -- Rust code (`{=let x = 1; =}`), so it stays untagged. A misspelled tag on a
  -- check is Rust and fails there, since a check needs bash.
  | '{' :: '=' :: rest => do
      let (name, afterName) := takeWhile isWordRest rest
      let tagged := ["bash", "rust"].contains (String.ofList name) &&
        match afterName with
        | next :: _ => next.isWhitespace
        | [] => false
      if tagged && String.ofList name == "bash" then
        let (raw, tail) ← readShell [] afterName
        pure (Token.shell (dedent raw).trimAsciiEnd.toString :: (← lexChars tail))
      else
        let (raw, tail) ← readCode [] (if tagged then afterName else rest)
        pure (Token.code raw :: (← lexChars tail))
  | '"' :: '"' :: '"' :: rest => do
      let (value, tail) ← readBlockText [] rest
      pure (Token.text (dedent value) :: (← lexChars tail))
  | '"' :: rest => do
      let (value, tail) ← readText [] rest
      pure (Token.text value :: (← lexChars tail))
  | c :: rest =>
      if c.isWhitespace then
        lexChars rest
      else if isWordStart c then
        let (suffix, tail) := takeWhile isWordRest rest
        do pure (Token.word (String.ofList (c :: suffix)) :: (← lexChars tail))
      else if c.isDigit then
        let (suffix, tail) := takeWhile (·.isDigit) rest
        let value := String.ofList (c :: suffix)
        match value.toNat? with
        | some value => do
            -- A unit binds to the number it touches. Taken here rather than in
            -- the parser because `3ns` and `3` followed by `ns` are the same
            -- two tokens otherwise, and so are `3` and the `input` after it.
            match tail with
            | unitStart :: unitRest =>
                if isWordStart unitStart then
                  let (unitSuffix, tail) := takeWhile isWordRest unitRest
                  let unit := String.ofList (unitStart :: unitSuffix)
                  let scale ← durationScale unit
                  pure (Token.duration (value * scale) :: (← lexChars tail))
                else
                  pure (Token.nat value :: (← lexChars tail))
            | [] => pure (Token.nat value :: (← lexChars tail))
        | none => throw s!"invalid natural number '{value}'"
      else if "(),;:{}?|=<>[].".contains c then
        do pure (Token.sym c.toString :: (← lexChars rest))
      else
        throw s!"unexpected character '{c}'"

def lex (source : String) : Except String (List Token) := lexChars source.toList

/-- What `per` counts: invocations of the agent, or the tags it runs in. -/
inductive LifetimeUnit where
  | task | tag
  deriving Repr, BEq

/-- `per 5 tasks`: how long an agent's native conversation lives, counted in
    the agent's own invocations or in the tags in which it is invoked. An
    agent without one keeps a single conversation for the whole run. -/
structure Lifetime where
  unit : LifetimeUnit
  count : Nat
  deriving Repr, BEq

/-- Where an `env` variable's value comes from: a vault entry, read when the
    run starts and never written into bytecode, or a literal the source
    carries. -/
inductive EnvSource where
  | vault : String -> EnvSource
  | literal : String -> EnvSource
  deriving Repr, BEq

/-- One variable OMAR sets in an agent's environment when it starts the
    agent's process. -/
structure EnvVar where
  name : String
  source : EnvSource
  deriving Repr, BEq

structure Agent where
  name : String
  backend : String
  lifetime : Option Lifetime := none
  /-- `Claude(model = "...")`: the model its worker runs, else the CLI's own
      default. -/
  model : Option String := none
  /-- What `env NAME(agent) = …` lines of its own team grant it, in
      declaration order. Nothing else is granted: not by a nested team, not
      by a sibling. -/
  env : Array EnvVar := #[]
  /-- The instance it belongs to. Every program instantiates, so this is never
      empty by the time elaboration is done. -/
  instance_ : String := ""
  deriving Repr

inductive PortKind where
  | input | output | action
  deriving Repr, BEq

/-- An argument of a physical action's source: a string, or, until the team is
    instantiated, the name of the team parameter that holds one. -/
inductive SourceArg where
  | text (value : String)
  | param (name : String)
  deriving Repr, BEq

/-- One source a physical action is `from`: `GitHub("omar-os/omar")`. Which
    names exist and what they take is the runtime's to say, as it is for an
    agent's backend, so a new source is no change to the language. -/
structure EventSource where
  name : String
  args : Array SourceArg
  deriving Repr, BEq

structure Port where
  name : String
  kind : PortKind
  type : String
  delay : Option Nat := none
  instance_ : String := ""
  /-- The type as the source spelled it, when that names an imported type:
      `list<Decision>` where `type` is the expanded refinement. The VM checks
      `type`; this is how the agent is told the name the program used. -/
  declared : Option String := none
  /-- A `physical action`: scheduled only from outside the run, and tagged at
      its arrival (spec §4.4). -/
  physical : Bool := false
  /-- Who may deliver to a physical action without access to OMAR. -/
  sources : Array EventSource := #[]
  /-- `// @title` above a physical action: what a client calls it. -/
  title : Option String := none
  deriving Repr

/-- `timer t(offset, period)`.

    A trigger that fires from the runtime's own clock rather than from another
    reaction. `period = 0` fires once, at `offset`; a non-zero period re-arms
    it forever. Both are logical time, the same unit an action's `delay` and a
    connection's `after` are counted in. -/
structure Timer where
  name : String
  offset : Nat
  period : Nat
  instance_ : String := ""
  /-- The `shutdown` trigger: fired once, at the run's last tag, rather than
      from the clock. Declared by the compiler for a team that reacts to it. -/
  shutdown : Bool := false
  deriving Repr

structure Connection where
  source : String
  target : String
  /-- `none` is a plain connection: instantaneous, the value present at the tag
      it was written. `some 0` is `after 0`, which costs a microstep — the way
      to close a loop without letting time pass. `some n` is n nanoseconds. -/
  delay : Option Nat
  deriving Repr

structure Reaction where
  id : String
  agent : String
  triggers : Array String
  effects : Array String
  contract : String
  prompt : String
  /-- Display metadata, separate from the execution identity and prompt. -/
  title : Option String := none
  description : Option String := none
  /-- A Rust body, when the reaction is code rather than a prompt. The two are
      exclusive: whichever the source gave, the other is empty. -/
  body : Option String := none
  /-- How long one invocation may take, in nanoseconds. `none` is no
      deadline. -/
  within : Option Nat := none
  /-- A Rust body run in the invocation's place once `within` passes, as a
      Lingua Franca deadline handler is. Without one, expiry is read off the
      contract. -/
  handler : Option String := none
  /-- A shell command a task's completion must pass: `omar_complete` runs it and
      accepts the completion only on exit 0. `none` accepts as soon as the
      contract holds. Tasks only; a code reaction has no completion to refuse. -/
  check : Option String := none
  instance_ : String := ""
  deriving Repr

/-- A compile-time team parameter, supplied by the instantiation in `main`. -/
structure Param where
  name : String
  type : String
  deriving Repr

/-- An argument to a team instantiation. Only the literal forms the lexer
    produces; parameters are constants, so there is nothing to evaluate. -/
inductive Literal where
  | int : Nat -> Literal
  | str : String -> Literal
  | bool : Bool -> Literal
  deriving Repr, BEq

private def literalText : Literal -> String
  | .int value => toString value
  | .str value => value
  | .bool value => toString value

private def literalType : Literal -> String
  | .int _ => "int"
  | .str _ => "string"
  | .bool _ => "bool"

structure Instance where
  name : String
  team : String
  args : Array Literal
  deriving Repr

/-- `state round : int = 0`. A value a code body reads and writes as
    `self.round`, and which outlives the invocation. -/
structure StateVar where
  name : String
  type : String
  initial : Literal
  instance_ : String := ""
  /-- For `context name(a, b) "…"`: the agents whose tasks are handed it
      before they run and asked to update it after. Empty for plain state. -/
  sharedBy : Array String := #[]
  /-- How a context should be kept, when the program says. -/
  directive : Option String := none
  deriving Repr

/-- A team parameter with the argument its instantiation bound to it. A
    constant, so it is carried rather than substituted: the generated Rust
    binds it the way it binds a port, and the body names it plainly. -/
structure ParamVal where
  name : String
  type : String
  value : Literal
  instance_ : String := ""
  deriving Repr

/-- A team as written: a template, which `main` instantiates. A team is never
    the program itself — that is what `main` is for. -/
structure TeamDecl where
  name : String
  params : Array Param
  agents : Array Agent
  ports : Array Port
  timers : Array Timer
  connections : Array Connection
  reactions : Array Reaction
  states : Array StateVar := #[]
  /-- Teams this one instantiates. A team is a template, so instantiating one
      inside another nests the template rather than sharing it: `b.a.out` is
      not `c.a.out`. -/
  instances : Array Instance := #[]
  /-- `setup {=bash ... =}`: a bash script run in each instance's workspace
      before any of its agents launch. At most one per team, never empty. -/
  setup : Option String := none
  deriving Repr

/-- `a.out -> b.in after 1`. Ends are qualified by instance, so unlike a
    team-local connection this one names four things rather than two. -/
structure InstanceConnection where
  sourceInstance : String
  sourcePort : String
  targetInstance : String
  targetPort : String
  delay : Option Nat
  deriving Repr

structure Main where
  /-- `main Name { … }` names the program. Without one it takes its source
      file's name, which a program submitted over the wire does not have. -/
  name : Option String
  instances : Array Instance
  connections : Array InstanceConnection
  deriving Repr

/-- What `main` instantiated: the container the diagram draws, and the team it
    came from. -/
structure InstanceDecl where
  name : String
  team : String
  /-- The instance that declared it, or empty for one `main` declared. -/
  parent : String := ""
  /-- The team's `setup` script, run once in this instance's workspace before
      any of its agents launch. Carried on the instance, so a changed script
      replaces the instance like a changed team does. -/
  setup : Option String := none
  deriving Repr

/-- `type Decision from "./schemas/decision.json"`, as the bytecode carries it:
    the name, the type it expands to, and what the schema said about it. Ports
    carry the expanded type, so the VM never needs this; the agent does, to be
    told `Decision` rather than the refinement spelled out. -/
structure SchemaType where
  name : String
  type : String
  title : Option String := none
  description : Option String := none
  deriving Repr

/-- The elaborated program. Names are flattened into one namespace because that
    is what the VM runs, but which instance each name came from is kept: it is
    structure, and rediscovering it by splitting on '.' downstream would be
    guessing at a convention rather than reading a fact. -/
structure Program where
  team : String
  instances : Array InstanceDecl
  agents : Array Agent
  ports : Array Port
  timers : Array Timer
  connections : Array Connection
  reactions : Array Reaction
  states : Array StateVar
  params : Array ParamVal
  types : Array SchemaType := #[]
  deriving Repr

abbrev Parser (α : Type) := List Token -> Except String (α × List Token)

private def word : Parser String
  | Token.word value :: rest => pure (value, rest)
  | tokens => throw s!"expected identifier, found {reprStr tokens.head?}"

private def expectWord (expected : String) : Parser Unit
  | Token.word actual :: rest =>
      if actual == expected then pure ((), rest)
      else throw s!"expected '{expected}', found '{actual}'"
  | tokens => throw s!"expected '{expected}', found {reprStr tokens.head?}"

private def expectSym (expected : String) : Parser Unit
  | Token.sym actual :: rest =>
      if actual == expected then pure ((), rest)
      else throw s!"expected '{expected}', found '{actual}'"
  | tokens => throw s!"expected '{expected}', found {reprStr tokens.head?}"

private def natural : Parser Nat
  | Token.nat value :: rest => pure (value, rest)
  | tokens => throw s!"expected natural number, found {reprStr tokens.head?}"

/-- A type as the VM sees it and as the source spelled it. The two differ only
    where an imported name is used: `list<Decision>` expands to the
    refinement, and the spelling is kept so the agent can be told the name. -/
private partial def parseType (aliases : Array (String × String)) : Parser (String × String)
  | Token.word "bool" :: rest => pure (("bool", "bool"), rest)
  | Token.word "int" :: rest => pure (("int", "int"), rest)
  | Token.word "float" :: rest => pure (("float", "float"), rest)
  | Token.word "string" :: rest => pure (("string", "string"), rest)
  | Token.word "path" :: rest => pure (("path", "path"), rest)
  | Token.word "bytes" :: rest => pure (("bytes", "bytes"), rest)
  | Token.word outer :: Token.sym "<" :: rest => do
      if outer != "list" && outer != "option" then
        throw s!"unknown generic type '{outer}'"
      let ((inner, spelled), rest) ← parseType aliases rest
      let (_, rest) ← expectSym ">" rest
      pure ((s!"{outer}<{inner}>", s!"{outer}<{spelled}>"), rest)
  | Token.word value :: rest =>
      match aliases.find? (fun entry => entry.1 == value) with
      | some (_, type) => pure ((type, value), rest)
      | none => throw s!"unknown port type '{value}'"
  | tokens => throw s!"expected port type, found {reprStr tokens.head?}"

/-- The spelling worth keeping: none when the source wrote the type as the VM
    sees it. -/
private def declaredName (type spelled : String) : Option String :=
  if spelled == type then none else some spelled

/-- A type for a port. Only a port may carry an imported type: the runtime
    holds state and parameters in built-in types alone, so accepting one here
    would compile a program that can never run. -/
private def parseScalarType (what : String) (aliases : Array (String × String))
    (name : String) : Parser String := fun tokens => do
  let ((type, spelled), rest) ← parseType aliases tokens
  if spelled != type then
    throw s!"{what} '{name}' cannot have schema type '{spelled}'; \
      state and parameters take built-in types, and a schema type is for ports"
  pure (type, rest)

/-- A model name a worker's command line can carry unquoted: no space, quote,
    or control character, and not mistakable for a flag. -/
private def validModel (model : String) : Bool :=
  !model.isEmpty && !model.startsWith "-" &&
    model.toList.all fun c => c.isAlphanum || "._:/@+-[]".contains c

/-- `Claude(model = "claude-haiku-5-5")`: what follows an agent's backend.
    Anything but `model` is refused rather than ignored, since a misspelled
    option would silently keep the model it meant to change. -/
private def parseAgentOptions (agent : String) :
    List Token -> Except String (Option String × List Token)
  | Token.sym "(" :: Token.word "model" :: Token.sym "=" :: Token.text value :: Token.sym ")" :: rest =>
      if !validModel value then
        throw s!"agent '{agent}' has invalid model '{value}'; use letters, digits and . _ : / @ + - [ ] \
          only, not starting with -"
      else pure (some value, rest)
  | Token.sym "(" :: Token.word "model" :: Token.sym "=" :: Token.text _ :: _ =>
      throw s!"agent '{agent}' options must be written (model = \"name\")"
  | Token.sym "(" :: Token.word "model" :: Token.sym "=" :: _ =>
      throw s!"agent '{agent}' model must be a quoted name, as in (model = \"name\")"
  | Token.sym "(" :: Token.word key :: Token.sym "=" :: _ =>
      throw s!"agent '{agent}' has unknown option '{key}'; the only option is model"
  | Token.sym "(" :: _ =>
      throw s!"agent '{agent}' options must be written (model = \"name\")"
  | rest => pure (none, rest)

/-- `Codex per tag`, `Codex per 5 tasks`: what follows an agent's backend.
    `per task` and `per tag` mean one of the unit; singular and plural are
    interchangeable after any count. Anything else after `per` is refused
    rather than ignored, since a misread lifetime would silently keep the
    conversation it meant to drop. -/
private def parseLifetime (agent : String) : Parser (Option Lifetime)
  | Token.word "per" :: rest =>
      let usage := s!"agent '{agent}' lifetime must be written per task, per tag, \
        per N tasks or per N tags"
      let unitOf (word : String) : Option LifetimeUnit :=
        if word == "task" || word == "tasks" then some .task
        else if word == "tag" || word == "tags" then some .tag
        else none
      match rest with
      | Token.word word :: rest =>
          match unitOf word with
          | some unit => pure (some { unit, count := 1 }, rest)
          | none => throw usage
      | Token.nat count :: Token.word word :: rest =>
          match unitOf word with
          | some unit =>
              if count == 0 then
                throw s!"agent '{agent}' lifetime must count at least 1, not per 0 {word}"
              else
                pure (some { unit, count }, rest)
          | none => throw usage
      | _ => throw usage
  | rest => pure (none, rest)

private partial def parseAgents (tokens : List Token) : Except String (Array Agent × List Token) := do
  match tokens with
  | Token.sym "]" :: _ => pure (#[], tokens)
  | _ =>
      let (name, tokens) ← word tokens
      let (_, tokens) ← expectSym ":" tokens
      let (backend, tokens) ← word tokens
      let (model, tokens) ← parseAgentOptions name tokens
      let (lifetime, tokens) ← parseLifetime name tokens
      -- Refused here, before any bytecode exists, in the runtime's words: a
      -- backend that cannot promise a fresh conversation, or one omarc does
      -- not know, would otherwise compile and fail once deployed. Resolved as
      -- the runtime resolves it: any case, any alias.
      if let some life := lifetime then
        if !Backends.freshConversation.any (·.contains backend.toLower) then
          let spelled := s!"per {if life.count == 1 then "" else s!"{life.count} "}\
            {match life.unit with | .task => "task" | .tag => "tag"}\
            {if life.count == 1 then "" else "s"}"
          throw s!"agent '{name}' resets its conversation ({spelled}), but backend \
            '{backend}' cannot start a fresh conversation; supported: \
            {", ".intercalate (Backends.freshConversation.map (·[0]!)).toList}"
      -- Likewise a model: a backend that cannot be told one would ignore it.
      if model.isSome && !Backends.modelSelectable.any (·.contains backend.toLower) then
        throw s!"agent '{name}' sets a model, but backend '{backend}' cannot take one; \
          supported: {", ".intercalate (Backends.modelSelectable.map (·[0]!)).toList}"
      let agent := { name, backend, lifetime, model : Agent }
      match tokens with
      | Token.sym "," :: rest =>
          let (agents, tail) ← parseAgents rest
          pure (#[agent] ++ agents, tail)
      | _ => pure (#[agent], tokens)

private partial def parseParams (aliases : Array (String × String)) (tokens : List Token) : Except String (Array Param × List Token) := do
  match tokens with
  | Token.sym ")" :: _ => pure (#[], tokens)
  | _ =>
      let (name, tokens) ← word tokens
      let (_, tokens) ← expectSym ":" tokens
      let (type, tokens) ← parseScalarType "parameter" aliases name tokens
      let param := { name, type : Param }
      match tokens with
      | Token.sym "," :: rest =>
          let (params, tail) ← parseParams aliases rest
          pure (#[param] ++ params, tail)
      | _ => pure (#[param], tokens)

private def kindName : PortKind -> String
  | .input => "input"
  | .output => "output"
  | .action => "action"

private def tokenSource : Token -> String
  | .annotation _ _ => "<annotation>"
  | .word value => value
  | .nat value => toString value
  | .duration value => s!"{value}ns"
  | .sym value => value
  | .text _ => "<prompt>"
  | .code _ => "<code>"
  | .shell _ => "<code>"

private def productionTargets (tokens : List Token) : Array String :=
  -- Keep only words which occur at the start of an atom. Literals always
  -- follow '=' and are skipped.
  let rec collect (expectAtom : Bool) (acc : Array String) : List Token -> Array String
    | [] => acc
    | Token.sym "=" :: rest => collect false acc rest
    | Token.sym "(" :: rest => collect true acc rest
    | Token.sym "|" :: rest => collect true acc rest
    | Token.sym "," :: rest => collect true acc rest
    | Token.sym "?" :: rest => collect false acc rest
    | Token.sym ")" :: rest => collect false acc rest
    | Token.word value :: rest =>
        if expectAtom then collect false (acc.push value) rest
        else collect false acc rest
    | _ :: rest => collect expectAtom acc rest
  collect true #[] tokens

private def duration : Parser Nat
  | Token.duration value :: rest => pure (value, rest)
  | Token.nat value :: _ => throw s!"duration '{value}' needs a unit, e.g. '{value}s'"
  | tokens => throw s!"expected a duration, found {reprStr tokens.head?}"

/-- A logical delay: a duration, or a bare zero.
    Zero is the same instant whatever unit it is written in, so it alone may go
    without one. Every other delay must say what it means. -/
private def delayValue : Parser Nat
  | Token.nat 0 :: rest => pure (0, rest)
  | tokens => duration tokens

/-- Brackets in an effect list hold a choice, `(a | b)`. Around the whole list,
    as in `-> (a, b)`, they add nothing and are dropped. A comma in any other
    has no meaning: no completion could meet that contract. -/
private def effectList (what : String) (tokens : List Token) : Except String (List Token) := do
  let scan (tokens : List Token) : Nat × Bool × Bool :=
    tokens.foldl (init := (0, false, false)) fun (depth, nested, choice) token =>
      match token with
      | Token.sym "(" => (depth + 1, nested, choice)
      | Token.sym ")" => (depth - 1, nested, choice)
      | Token.sym "," => (depth, nested || depth > 0, choice)
      | Token.sym "|" => (depth, nested, choice || depth == 0)
      | _ => (depth, nested, choice)
  let inner := (tokens.drop 1).dropLast
  let (open_, _, choice) := scan inner
  let bracketed := tokens.head? == some (Token.sym "(") && tokens.getLast? == some (Token.sym ")")
  let tokens := if bracketed && open_ == 0 && !choice then inner else tokens
  if (scan tokens).2.1 then
    throw s!"{what} has a comma inside brackets in its effects: \
      `a, b` sets both, `(a | b)` sets one of them"
  pure tokens

/-- Everything between `->` and the prompt string or code body of `what`. -/
private partial def takeContract (what : String) (acc : List Token) :
    List Token -> Except String (List Token × List Token)
  | [] | Token.sym "}" :: _ => throw s!"{what} has no prompt or code block after its effects"
  | tokens@(Token.text _ :: _) => do pure (← effectList what acc.reverse, tokens)
  | tokens@(Token.code _ :: _) => do pure (← effectList what acc.reverse, tokens)
  | Token.shell _ :: _ => throw "a reaction body is Rust: only a task's `check` or a team's `setup` runs bash"
  | Token.word "within" :: _ =>
      throw "`within(...)` follows the prompt or code body: \
        `task a(x) -> y \"...\" within(30s) {= ... =}`"
  -- `inner.brief`, a contained instance's input, is one effect name.
  | Token.word head :: Token.sym "." :: Token.word member :: rest =>
      takeContract what (Token.word s!"{head}.{member}" :: acc) rest
  | token :: rest => takeContract what (token :: acc) rest

/-- `within(30s) {= ... =}` after a task's prompt or a reaction's body. The
    handler is required: it, not the contract, says what expiry means. -/
private def deadlineClause : Parser (Option Nat × Option String)
  | Token.word "within" :: tail => do
      let (_, tail) ← expectSym "(" tail
      let (value, tail) ← duration tail
      let (_, tail) ← expectSym ")" tail
      match tail with
      | Token.code handler :: rest => pure ((some value, some handler), rest)
      | Token.shell _ :: _ => throw "a deadline handler is Rust: only a task's `check` or a team's `setup` runs bash"
      | _ => throw "`within(...)` needs a handler: write `within(2h) {= ... =}`"
  -- A paused run's checkpointed source may predate the required handler;
  -- `markBareWithin` marks its bare deadlines so the diff still reads them.
  | Token.word "bare within" :: tail => do
      let (_, tail) ← expectSym "(" tail
      let (value, tail) ← duration tail
      let (_, tail) ← expectSym ")" tail
      pure ((some value, none), tail)
  | tokens => pure ((none, none), tokens)

/-- A task's `check {=bash ... =}` and `within(...) {= ... =}`, in either
    order, each at most once. `check -> x` is still a connection from a port of
    that name, so only a block makes it a clause. -/
private partial def taskClauses (check : Option String) (deadline : Option Nat × Option String) :
    Parser (Option String × (Option Nat × Option String))
  | Token.word "check" :: Token.shell script :: tail =>
      if check.isSome then throw "the task declares more than one check; combine the scripts in one"
      else if script.trimAscii.isEmpty then throw "the task's check is empty"
      else taskClauses (some script) deadline tail
  | Token.word "check" :: Token.code _ :: _ =>
      throw "a check runs bash: write `check {=bash ... =}`"
  | Token.word "check" :: Token.text _ :: _ =>
      throw "a check is a bash block, not a string: write `check {=bash ... =}`"
  | tokens@(Token.word "within" :: _) | tokens@(Token.word "bare within" :: _) =>
      if deadline.1.isSome then throw "the task declares more than one `within(...)`"
      else do
        let (deadline, rest) ← deadlineClause tokens
        taskClauses check deadline rest
  | tokens => pure ((check, deadline), tokens)

/-- `port`, or `instance.port` written as one dotted name. -/
private def qualifiedTail (head : String) : Parser String
  | Token.sym "." :: rest => do
      let (member, rest) ← word rest
      pure (s!"{head}.{member}", rest)
  | tokens => pure (head, tokens)

private partial def parseDependencies (acc : Array String) : Parser (Array String)
  | Token.sym ")" :: rest => pure (acc, rest)
  | tokens => do
      let (name, tokens) ← word tokens
      -- `refine.out` reads a contained instance's output, which is how a team
      -- observes what it instantiated.
      let (name, tokens) ← qualifiedTail name tokens
      match tokens with
      | Token.sym "," :: rest => parseDependencies (acc.push name) rest
      | Token.sym ")" :: rest => pure (acc.push name, rest)
      | _ => throw "expected ',' or ')' in prompt dependencies"

private def literal : Parser Literal
  | Token.nat value :: rest => pure (Literal.int value, rest)
  | Token.text value :: rest => pure (Literal.str value, rest)
  | Token.word "true" :: rest => pure (Literal.bool true, rest)
  | Token.word "false" :: rest => pure (Literal.bool false, rest)
  | tokens => throw s!"expected an int, bool, or string literal, found {reprStr tokens.head?}"

private partial def parseArgs (acc : Array Literal) : Parser (Array Literal)
  | Token.sym ")" :: rest => pure (acc, rest)
  | tokens => do
      let (value, tokens) ← literal tokens
      match tokens with
      | Token.sym "," :: rest => parseArgs (acc.push value) rest
      | Token.sym ")" :: rest => pure (acc.push value, rest)
      | _ => throw "expected ',' or ')' in team arguments"

private def parseActionDelay : Parser (Option Nat)
  | Token.sym "(" :: Token.word "delay" :: Token.sym "=" :: rest => do
      let (delay, rest) ← delayValue rest
      let (_, rest) ← expectSym ")" rest
      pure (some delay, rest)
  | tokens => pure (none, tokens)

/-- `a, b)`: the names a `context` or an `env` lists, through the closing
    parenthesis. `what` is how an error names the declaration. -/
private partial def parseNames (what : String) (acc : Array String) : Parser (Array String)
  | Token.sym ")" :: rest =>
      if acc.isEmpty then throw s!"{what} lists no agents; name the agents that get it"
      else pure (acc, rest)
  | tokens => do
      let (name, rest) ← word tokens
      match rest with
      | Token.sym "," :: rest => parseNames what (acc.push name) rest
      | Token.sym ")" :: _ => parseNames what (acc.push name) rest
      | _ => throw s!"expected ',' or ')' after '{name}' in {what}'s agents"

/-- `env NAME(a, b) = …` before it is attached to the agents it lists. -/
structure EnvGrant where
  name : String
  agents : Array String
  source : EnvSource
  deriving Repr

/-- An environment variable name, as POSIX shells take one. -/
def validEnvName (name : String) : Bool :=
  match name.toList with
  | first :: rest => (first.isAlpha || first == '_') && rest.all (fun c => c.isAlphanum || c == '_')
  | [] => false

/-- Names a grant may not set, because they steer the agent's process rather
    than hand it data. Mirrored by `topology::ENV_DENIED` in the runtime.
    Exact names: where binaries and libraries are found (`PATH`), who and
    where the process is, which is where CLIs keep their logins (`HOME`,
    `USER`, `LOGNAME`, `SHELL`, `PWD`, `OLDPWD`), the pane's terminal (`TERM`),
    the instance's temp directory OMAR sets (`TMPDIR`), code a shell runs or
    behaviour it changes at start (`IFS`, `ENV`, `BASH_ENV`, `CDPATH`,
    `PROMPT_COMMAND`, `SHELLOPTS`, `BASHOPTS`, `PS4`), code every Node CLI
    loads, Claude's and Codex's included (`NODE_OPTIONS`, `NODE_PATH`), and
    the operator's SSH agent (`SSH_AUTH_SOCK`). -/
def envDeniedNames : Array String := #[
  "PATH", "HOME", "USER", "LOGNAME", "SHELL", "PWD", "OLDPWD", "TERM", "TMPDIR",
  "IFS", "ENV", "BASH_ENV", "CDPATH", "PROMPT_COMMAND", "SHELLOPTS", "BASHOPTS", "PS4",
  "NODE_OPTIONS", "NODE_PATH", "SSH_AUTH_SOCK"]

/-- Prefixes likewise: the dynamic loaders (`LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`
    and the rest), OMAR's own variables (`OMAR_WORKTREE`, its attempt marker),
    tmux's (`TMUX`, `TMUX_PANE`), exported shell functions (`BASH_FUNC_`), and
    where CLIs find their config and login files (`XDG_`). -/
def envDeniedPrefixes : Array String := #["LD_", "DYLD_", "OMAR_", "TMUX", "BASH_FUNC_", "XDG_"]

def envDenied (name : String) : Bool :=
  envDeniedNames.contains name || envDeniedPrefixes.any fun p => name.startsWith p

/-- A vault entry's name as the vault takes it (`vault::check_name`): path-like
    segments of letters, digits, `.`, `_` and `-`, at most 128 bytes. -/
def validVaultId (id : String) : Bool :=
  !id.isEmpty && id.utf8ByteSize ≤ 128 && (id.splitOn "/").all fun segment =>
    !segment.isEmpty && segment != "." && segment != ".." &&
      segment.all fun c => (c.isAlphanum && c.toNat < 128) || c == '.' || c == '_' || c == '-'

/-- Vault entries that are OMAR's, never a program's to hand out: its own
    records (`omar/`, the browser logins), the messaging tokens (`slack/`),
    backend API keys (`backends/`), which each agent gets only for its own
    backend, implicitly, and the tokens webhook deliveries are checked against
    (`webhooks/`), which a program names by its `from`. -/
def vaultReserved : Array String := #["omar/", "slack/", "backends/", "webhooks/"]

/-- Prefixes of well-known credentials. A literal starting with one is most
    likely a secret written into the source, where anyone who reads the
    program sees it. -/
def credentialPrefixes : Array String := #[
  "sk_live_", "rk_live_", "sk-ant-", "sk-proj-", "ghp_", "gho_", "ghs_", "github_pat_",
  "xoxb-", "xoxp-", "xoxa-", "AKIA"]

private partial def parseSourceArgs (what : String) (acc : Array SourceArg) :
    Parser (Array SourceArg) := fun tokens => do
  let expected := s!"{what} takes strings or team parameters, separated by commas"
  let (arg, rest) ← match tokens with
    | Token.text value :: rest => pure (SourceArg.text value, rest)
    | Token.word name :: rest => pure (SourceArg.param name, rest)
    | _ => throw expected
  match rest with
  | Token.sym "," :: rest => parseSourceArgs what (acc.push arg) rest
  | Token.sym ")" :: rest => pure (acc.push arg, rest)
  | _ => throw expected

private partial def parseSources (what : String) (acc : Array EventSource) :
    Parser (Array EventSource) := fun tokens => do
  let (name, args, rest) ← match tokens with
    | Token.word name :: Token.sym "(" :: Token.sym ")" :: rest => pure (name, #[], rest)
    | Token.word name :: Token.sym "(" :: rest => do
        let (args, rest) ← parseSourceArgs s!"{what}: {name}(…)" #[] rest
        pure (name, args, rest)
    | Token.word name :: _ => throw s!"{what}: a source takes its arguments in parentheses, \
        e.g. from {name}(\"NAME\")"
    | _ => throw s!"{what}: after `from`, name a source, e.g. from Webhook(\"NAME\")"
  match rest with
  | Token.sym "," :: rest => parseSources what (acc.push { name, args }) rest
  | rest => pure (acc.push { name, args }, rest)

/-- `from S(...), S(...)` after a physical action, if it is there. A port may
    itself be named `from`, so the word counts only before another. -/
private def parseFrom (what : String) : Parser (Array EventSource)
  | Token.word "from" :: Token.word name :: rest => parseSources what #[] (Token.word name :: rest)
  | rest => pure (#[], rest)

private partial def parseDeclarations
    (aliases : Array (String × String))
    (reactionIndex : Nat)
    (ports : Array Port)
    (timers : Array Timer)
    (connections : Array Connection)
    (reactions : Array Reaction)
    (instances : Array Instance)
    (states : Array StateVar)
    (setup : Option String) (envs : Array EnvGrant) (tokens : List Token) :
      Except String
        (Array Port × Array Timer × Array Connection × Array Reaction × Array Instance ×
          Array StateVar × Option String × Array EnvGrant × List Token) := do
  let (title, description, tokens) := match tokens with
    | Token.annotation title description :: rest => (title, description, rest)
    | _ => (none, none, tokens)
  match tokens with
  | Token.sym "}" :: rest =>
      pure (ports, timers, connections, reactions, instances, states, setup, envs, rest)
  -- `a = A();` ends with an optional semicolon; it separates declarations and
  -- means nothing else.
  | Token.sym ";" :: rest =>
      parseDeclarations aliases reactionIndex ports timers connections reactions instances states setup envs rest
  | Token.word "input" :: rest => do
      let (name, rest) ← word rest
      let (_, rest) ← expectSym ":" rest
      let ((type, spelled), rest) ← parseType aliases rest
      parseDeclarations aliases reactionIndex
        (ports.push { name, kind := .input, type, declared := declaredName type spelled })
        timers connections reactions instances states setup envs rest
  | Token.word "output" :: rest => do
      let (name, rest) ← word rest
      let (_, rest) ← expectSym ":" rest
      let ((type, spelled), rest) ← parseType aliases rest
      parseDeclarations aliases reactionIndex
        (ports.push { name, kind := .output, type, declared := declaredName type spelled })
        timers connections reactions instances states setup envs rest
  | Token.word "physical" :: Token.word "action" :: rest => do
      let (name, rest) ← word rest
      let what := s!"physical action '{name}'"
      if description.isSome then
        throw s!"{what} takes // @title only; say the rest in a plain comment"
      let (delay, rest) ← parseActionDelay rest
      let ((type, spelled), rest) ← match rest with
        | Token.sym ":" :: tail => parseType aliases tail
        | _ => pure (("signal", "signal"), rest)
      let (sources, rest) ← parseFrom what rest
      parseDeclarations aliases reactionIndex
        (ports.push { name, kind := .action, type, delay, declared := declaredName type spelled,
                      physical := true, sources, title })
        timers connections reactions instances states setup envs rest
  | Token.word "action" :: rest => do
      let (name, rest) ← word rest
      let (delay, rest) ← parseActionDelay rest
      let bare ← match rest with
        | Token.sym ":" :: tail => (·.2) <$> parseType aliases tail
        | _ => pure rest
      if let Token.word "from" :: Token.word _ :: _ := bare then
        throw s!"action '{name}' has a `from`; only a physical action hears from outside, \
          so declare it `physical action {name}`"
      match rest with
      | Token.sym ":" :: tail =>
          let ((type, spelled), tail) ← parseType aliases tail
          parseDeclarations aliases reactionIndex
            (ports.push { name, kind := .action, type, delay, declared := declaredName type spelled })
            timers connections reactions instances states setup envs tail
      | _ =>
          parseDeclarations aliases reactionIndex (ports.push { name, kind := .action, type := "signal", delay }) timers connections reactions instances states setup envs rest
  | Token.word "timer" :: rest => do
      let (name, rest) ← word rest
      let (_, rest) ← expectSym "(" rest
      let (offset, rest) ← delayValue rest
      let (_, rest) ← expectSym "," rest
      let (period, rest) ← delayValue rest
      let (_, rest) ← expectSym ")" rest
      parseDeclarations aliases reactionIndex ports (timers.push { name, offset, period }) connections reactions instances states setup envs rest
  -- `state round : int = 0`: a value a code body keeps between invocations.
  | Token.word "state" :: rest => do
      let (name, rest) ← word rest
      let (_, rest) ← expectSym ":" rest
      let (type, rest) ← parseScalarType "state" aliases name rest
      let (_, rest) ← expectSym "=" rest
      let (initial, rest) ← literal rest
      parseDeclarations aliases reactionIndex ports timers connections reactions instances
        (states.push { name, type, initial }) setup envs rest
  -- `setup {=bash ... =}`: run once in each instance's workspace before its
  -- agents launch. One per team, and a script that says nothing is a mistake.
  | Token.word "setup" :: Token.shell script :: rest => do
      if setup.isSome then throw "team declares more than one setup; combine the scripts in one"
      if script.trimAscii.isEmpty then throw "setup script is empty"
      parseDeclarations aliases reactionIndex ports timers connections reactions instances states
        (some script) envs rest
  | Token.word "setup" :: Token.code _ :: _ =>
      throw "a setup runs bash: write `setup {=bash ... =}`"
  | Token.word "setup" :: Token.text _ :: _ =>
      throw "a setup is a bash block, not a string: write `setup {=bash ... =}`"
  -- `context notes(planner, coder) "…"`: state the listed agents' tasks are
  -- handed before they run and asked to update after. Matched with the name
  -- and `(` after it, so a port named `context` still connects.
  | Token.word "context" :: Token.word name :: Token.sym "(" :: rest => do
      let (agents, rest) ← parseNames "a context" #[] rest
      let (directive, rest) := match rest with
        | Token.text text :: tail => (some text, tail)
        | _ => (none, rest)
      parseDeclarations aliases reactionIndex ports timers connections reactions instances
        (states.push { name, type := "string", initial := .str "", sharedBy := agents, directive })
        setup envs rest
  -- `env STRIPE_KEY(coder) = vault("stripe/api_key")` or `= "literal"`: a
  -- variable OMAR sets in the listed agents' environment when it starts them.
  -- Matched with the name and `(` after it, so a port named `env` still
  -- connects.
  | Token.word "env" :: Token.word name :: Token.sym "(" :: rest => do
      let (agents, rest) ← parseNames s!"env '{name}'" #[] rest
      let (_, rest) ← expectSym "=" rest
      let (source, rest) ← match rest with
        | Token.word "vault" :: Token.sym "(" :: Token.text id :: Token.sym ")" :: tail =>
            pure (EnvSource.vault id, tail)
        | Token.word "vault" :: _ =>
            throw s!"env '{name}': write vault(\"name\"), the vault entry's name as a string"
        | Token.text value :: tail => pure (EnvSource.literal value, tail)
        | _ => throw s!"env '{name}' is a string or vault(\"name\")"
      parseDeclarations aliases reactionIndex ports timers connections reactions instances states
        setup (envs.push { name, agents, source }) rest
  | Token.word name :: Token.sym "=" :: rest => do
      let (team, rest) ← word rest
      let (_, rest) ← expectSym "(" rest
      let (args, rest) ← parseArgs #[] rest
      parseDeclarations aliases reactionIndex ports timers connections reactions
        (instances.push { name, team, args }) states setup envs rest
  | Token.word "task" :: rest => do
      let (agent, rest) ← word rest
      let (_, rest) ← expectSym "(" rest
      let (triggers, rest) ← parseDependencies #[] rest
      let (_, rest) ← expectSym "->" rest
      let (contractTokens, rest) ← takeContract s!"the task of '{agent}'" [] rest
      let (prompt, rest) ← match rest with
        | Token.text prompt :: tail => pure (prompt, tail)
        | _ => throw "expected the task's prompt string after the production contract"
      -- `check` and `within(30s) {= ... =}` follow the prompt in either
      -- order; the deadline bounds the check wherever it is written.
      let ((check, (within, handler)), rest) ← taskClauses none (none, none) rest
      let effects := productionTargets contractTokens
      let contract := String.intercalate " " (contractTokens.map tokenSource)
      let reaction := {
        id := s!"reaction.{reactionIndex}"
        agent, triggers, effects, contract, prompt, within, handler, check, title, description
      }
      parseDeclarations aliases (reactionIndex + 1) ports timers connections (reactions.push reaction) instances states setup envs rest
  -- `task` asks an agent, `reaction` just runs, so a reaction names none.
  | Token.word "reaction" :: rest => do
      let (_, rest) ← expectSym "(" rest
      let (triggers, rest) ← parseDependencies #[] rest
      let (_, rest) ← expectSym "->" rest
      let (contractTokens, rest) ← takeContract "a reaction" [] rest
      let (body, rest) ← match rest with
        | Token.code body :: tail => pure (body, tail)
        | _ => throw "expected code block after production contract"
      -- `within(30s) {= ... =}` bounds a body the way it bounds an agent: an
      -- expired body is killed unwritten, and its handler decides.
      let ((within, handler), rest) ← deadlineClause rest
      -- A body completes by returning; there is no `omar_complete` to check.
      if let Token.word "check" :: Token.shell _ :: _ := rest then
        throw "a check applies to a task, not a code reaction: a body completes by returning"
      let effects := productionTargets contractTokens
      let contract := String.intercalate " " (contractTokens.map tokenSource)
      let reaction := {
        id := s!"reaction.{reactionIndex}"
        agent := "", triggers, effects, contract, prompt := "", body := some body, within,
        handler, title, description
      }
      parseDeclarations aliases (reactionIndex + 1) ports timers connections (reactions.push reaction) instances states setup envs rest
  -- What follows a team is not part of it, so its closing brace is missing.
  | Token.word "main" :: Token.sym "{" :: _
  | Token.word "main" :: Token.word _ :: Token.sym "{" :: _ =>
      throw "missing '}' at the end of the team, before 'main'"
  | Token.word "team" :: Token.word next :: _ =>
      throw s!"missing '}' at the end of the team, before 'team {next}'"
  | Token.word first :: rest => do
      -- An endpoint is either a port of this team or `instance.port` of one it
      -- instantiated. Both are one name once the instance path is prepended,
      -- so the dot is kept rather than resolved here.
      let (source, rest) ← qualifiedTail first rest
      let (_, rest) ← expectSym "->" rest
      let (target, rest) ← word rest
      let (target, rest) ← qualifiedTail target rest
      -- Written or not written are different things. No `after` is a plain
      -- connection and costs nothing; `after 0` costs a microstep.
      let (delay, rest) ← match rest with
        | Token.word "after" :: tail => do
            let (value, tail) ← delayValue tail
            pure (some value, tail)
        | _ => pure (none, rest)
      parseDeclarations aliases reactionIndex ports timers (connections.push { source, target, delay }) reactions instances states setup envs rest
  | token :: _ => throw s!"unexpected token in team body: {reprStr token}"
  | [] => throw "missing '}' at the end of the team"

/-- Check a team's `env` lines and give each listed agent its variables. Only
    this team's agents can be listed, so a grant never reaches a nested or a
    sibling team. -/
private def grantEnv (team : String) (agents : Array Agent) (envs : Array EnvGrant) :
    Except String (Array Agent) := do
  for grant in envs do
    let what := s!"env '{grant.name}'"
    if !validEnvName grant.name then
      throw s!"{what} is not an environment variable name: use letters, digits and '_', \
        not starting with a digit"
    if envDenied grant.name then
      throw s!"{what} would change how the agent's process runs, not hand it data; \
        OMAR does not let a program set it (nor {", ".intercalate envDeniedNames.toList}, \
        or names starting {", ".intercalate envDeniedPrefixes.toList})"
    for agent in grant.agents do
      match agents.find? (·.name == agent) with
      | none => throw s!"{what} lists '{agent}', which is not an agent of team '{team}'"
      -- Answered from Mission Control's panel: no process to set it in.
      | some found =>
          if found.backend.toLower == "web" then
            throw s!"{what} lists '{agent}', a Web agent; it has no process to set it in"
    if grant.agents.toList.eraseDups.length != grant.agents.size then
      throw s!"{what} lists an agent twice"
    match grant.source with
    | .vault id =>
        if !validVaultId id then
          throw s!"{what}: vault(\"{id}\") is not a vault entry name: use letters, digits, \
            '.', '_' and '-', in segments split by '/'"
        if let some reserved := vaultReserved.find? fun p => id.startsWith p then
          throw s!"{what}: vault(\"{id}\") is OMAR's own ({reserved}*), not a program's to grant"
    | .literal value =>
        if let some known := credentialPrefixes.find? fun p => value.trimAscii.toString.startsWith p then
          dbg_trace s!"warning: {what} is a literal that looks like a credential ({known}…); \
            anyone who reads the program sees it. Keep it in the vault instead: \
            omar secret set NAME, then env {grant.name}(…) = vault(\"NAME\")"
          pure ()
  agents.mapM fun agent => do
    let mine := envs.filter (·.agents.contains agent.name)
    let names := mine.map (·.name)
    if let some twice := names.find? (fun n => (names.filter (· == n)).size > 1) then
      throw s!"env '{twice}' is granted to '{agent.name}' twice; an agent gets one value per name"
    pure { agent with env := mine.map fun grant => { name := grant.name, source := grant.source } }

private def parseTeam (aliases : Array (String × String)) : Parser TeamDecl := fun tokens => do
  let (_, tokens) ← expectWord "team" tokens
  let (name, tokens) ← word tokens
  -- Both lists are optional: a team with neither parameters nor agents is
  -- just `team Name { ... }`.
  let (params, tokens) ← match tokens with
    | Token.sym "(" :: rest => do
        let (params, rest) ← parseParams aliases rest
        let (_, rest) ← expectSym ")" rest
        pure (params, rest)
    | _ => pure (#[], tokens)
  let (agents, tokens) ← match tokens with
    | Token.sym "[" :: rest => do
        let (agents, rest) ← parseAgents rest
        let (_, rest) ← expectSym "]" rest
        pure (agents, rest)
    | _ => pure (#[], tokens)
  let (_, tokens) ← expectSym "{" tokens
  let (ports, timers, connections, reactions, instances, states, setup, envs, tokens) ←
    parseDeclarations aliases 0 #[] #[] #[] #[] #[] #[] none #[] tokens
  let agents ← grantEnv name agents envs
  -- `shutdown` is the runtime's, so a team cannot declare something by that
  -- name, and reacting to it is what declares it.
  for var in states do
    for agent in var.sharedBy do
      match agents.find? (·.name == agent) with
      | none =>
          throw s!"context '{var.name}' lists '{agent}', which is not an agent of team '{name}'"
      -- A `Web` agent is answered from Mission Control's panel, which cannot
      -- yet show a context or set or keep one, so every completion would be
      -- refused. Matched as the runtime matches backends: case aside.
      | some found =>
          if found.backend.toLower == "web" then
            throw s!"context '{var.name}' lists '{agent}', a Web agent; \
              Mission Control can't keep a context yet"
    if var.sharedBy.toList.eraseDups.length != var.sharedBy.size then
      throw s!"context '{var.name}' lists an agent twice"
  let declared := ports.map (·.name) ++ timers.map (·.name) ++ states.map (·.name)
  if declared.contains "shutdown" then
    throw s!"team '{name}' declares 'shutdown', which is the trigger the run's last tag fires"
  let timers := if reactions.any (·.triggers.contains "shutdown") then
      timers.push { name := "shutdown", offset := 0, period := 0, shutdown := true }
    else timers
  pure ({ name, params, agents, ports, timers, connections, reactions, instances, states, setup }, tokens)

private partial def parseMainBody
    (instances : Array Instance)
    (connections : Array InstanceConnection) :
    List Token -> Except String (Array Instance × Array InstanceConnection × List Token)
  | Token.sym "}" :: rest => pure (instances, connections, rest)
  | Token.word name :: Token.sym "=" :: rest => do
      let (team, rest) ← word rest
      let (_, rest) ← expectSym "(" rest
      let (args, rest) ← parseArgs #[] rest
      parseMainBody (instances.push { name, team, args }) connections rest
  | Token.word sourceInstance :: Token.sym "." :: rest => do
      let (sourcePort, rest) ← word rest
      let (_, rest) ← expectSym "->" rest
      let (targetInstance, rest) ← word rest
      let (_, rest) ← expectSym "." rest
      let (targetPort, rest) ← word rest
      -- As in a team body: no `after` is instantaneous, `after 0` is a
      -- microstep, which is the only way to close a loop between instances
      -- without letting time pass.
      let (delay, rest) ← match rest with
        | Token.word "after" :: tail => do
            let (value, tail) ← delayValue tail
            pure (some value, tail)
        | _ => pure (none, rest)
      let connection :=
        { sourceInstance, sourcePort, targetInstance, targetPort, delay : InstanceConnection }
      parseMainBody instances (connections.push connection) rest
  | token :: _ => throw s!"unexpected token in main: {reprStr token}"
  | [] => throw "unterminated main block"

private def parseMain : Parser Main := fun tokens => do
  let (_, tokens) ← expectWord "main" tokens
  let (name, tokens) := match tokens with
    | Token.word name :: rest => (some name, rest)
    | _ => (none, tokens)
  let (_, tokens) ← expectSym "{" tokens
  let (instances, connections, tokens) ← parseMainBody #[] #[] tokens
  pure ({ name, instances, connections }, tokens)

private partial def parseTeams (aliases : Array (String × String)) (acc : Array TeamDecl) :
    List Token -> Except String (Array TeamDecl × List Token)
  | [] => pure (acc, [])
  | tokens@(Token.word "main" :: _) => pure (acc, tokens)
  | tokens => do
      let (decl, tokens) ← parseTeam aliases tokens
      parseTeams aliases (acc.push decl) tokens

private def containsName (names : Array String) (name : String) : Bool :=
  names.any (· == name)

private def ensureUnique (kind : String) (names : Array String) : Except String Unit :=
  let rec loop (seen : Array String) : List String -> Except String Unit
    | [] => pure ()
    | name :: rest =>
        if containsName seen name then throw s!"duplicate {kind} '{name}'"
        else loop (seen.push name) rest
  loop #[] names.toList

/-- The end of an interpolation's inside: the `)` that closes it, past
    nested parentheses and comments, exactly as the runtime scans it. -/
private partial def interpolationEnd (depth : Nat) (acc : List Char) :
    List Char -> Option (List Char × List Char)
  | [] => none
  | '/' :: '/' :: rest =>
      let (comment, rest) := rest.span (· != '\n')
      interpolationEnd depth (acc ++ '/' :: '/' :: comment) rest
  | '/' :: '*' :: rest =>
      let rec skip (seen : List Char) : List Char -> List Char × List Char
        | '*' :: '/' :: tail => (seen ++ ['*', '/'], tail)
        | c :: tail => skip (seen ++ [c]) tail
        | [] => (seen, [])
      let (comment, rest) := skip [] rest
      interpolationEnd depth (acc ++ '/' :: '*' :: comment) rest
  | '(' :: rest => interpolationEnd (depth + 1) (acc ++ ['(']) rest
  | ')' :: rest =>
      if depth == 0 then some (acc, rest) else interpolationEnd (depth - 1) (acc ++ [')']) rest
  | c :: rest => interpolationEnd depth (acc ++ [c]) rest

/-- The name an interpolation reads: its first word once comments are gone,
    the runtime's reading of `$( name /* note */ )`. -/
private partial def interpolationName (inside : List Char) : Option String :=
  let rec strip (acc : List Char) : List Char -> List Char
    | '/' :: '/' :: _ => acc
    | '/' :: '*' :: rest =>
        let rec skip : List Char -> List Char
          | '*' :: '/' :: tail => tail
          | _ :: tail => skip tail
          | [] => []
        strip (acc ++ [' ']) (skip rest)
    | c :: rest => strip (acc ++ [c]) rest
    | [] => acc
  let words := (String.ofList (strip [] inside)).split Char.isWhitespace
  (words.toList.map (·.toString)).find? (!·.isEmpty)

/-- Rewrite every `$(…)` in a prompt to `$(name')`, where `name'` is what
    `rename` makes of the name it reads, and collect those names. The whole
    interpolation is replaced by a value at run time, so its comments go
    nowhere either way. -/
private partial def rewriteInterpolations (rename : String -> String)
    (out : String) (names : Array String) :
    List Char -> Except String (String × Array String)
  | '$' :: '(' :: rest =>
      match interpolationEnd 0 [] rest with
      | none => throw "a prompt has an unterminated $( interpolation"
      | some (inside, rest) =>
          match interpolationName inside with
          | none => throw "a prompt has an empty $( ) interpolation"
          | some name =>
              let name := rename name
              rewriteInterpolations rename (out ++ s!"$({name})") (names.push name) rest
  | c :: rest => rewriteInterpolations rename (out.push c) names rest
  | [] => pure (out, names)

/-- The names a prompt interpolates, as the runtime will look them up. -/
private def promptReads (prompt : String) : Except String (Array String) :=
  return (← rewriteInterpolations id "" #[] prompt.toList).2

private def validate (program : Program) : Except String Program := do
  let agentNames := program.agents.map (·.name)
  let portNames := program.ports.map (·.name)
  let connectionNames := program.connections.map fun connection =>
    s!"{connection.source}->{connection.target}"
  let timerNames := program.timers.map (·.name)
  ensureUnique "agent" agentNames
  ensureUnique "port" portNames
  ensureUnique "timer" timerNames
  ensureUnique "connection" connectionNames
  for timer in program.timers do
    if containsName portNames timer.name then
      throw s!"timer '{timer.name}' is also a port; a trigger has one name"
    if timer.offset == 0 && timer.period == 0 && !timer.shutdown then
      throw s!"timer '{timer.name}' never fires; give it an offset, a period, or both"
  ensureUnique "state" (program.states.map (·.name))
  for var in program.states do
    let kind := if var.sharedBy.isEmpty then "state" else "context"
    if containsName portNames var.name || containsName timerNames var.name then
      throw s!"{kind} '{var.name}' is also a port or timer; a name means one thing"
    -- OMAR's types, not the host's, so a value can be recorded and shown.
    if var.type != "int" && var.type != "bool" && var.type != "string" then
      throw s!"state '{var.name}' is {var.type}; state is int, bool, or string"
    if literalType var.initial != var.type then
      throw s!"state '{var.name}' is {var.type} but starts as {literalType var.initial}"
  let stateNames := program.states.map (·.name)
  for param in program.params do
    if containsName portNames param.name || containsName timerNames param.name
        || containsName stateNames param.name then
      throw s!"parameter '{param.name}' is also a port, timer or state; \
        a body could not tell them apart"
  for reaction in program.reactions do
    if reaction.body.isNone && !containsName agentNames reaction.agent then
      throw s!"reaction references unknown agent '{reaction.agent}'"
    -- A body may read an enum port: what arrives was checked against the enum
    -- when it was written. It may not write one, because the Rust `String` it
    -- writes through admits anything. And it carries scalars only, so a
    -- `list` or `option` port is out of its reach either way -- said here,
    -- where the source is, rather than by the verifier against the bytecode.
    -- A deadline handler is a body too, and binds the same names. Its writes
    -- are checked against the port types when it answers, so it may write an
    -- enum: a fallback decision is what one is for.
    if reaction.body.isSome || reaction.handler.isSome then
      for port in program.ports do
        if containsName reaction.triggers port.name || containsName reaction.effects port.name then
          if port.type.startsWith "list<" || port.type.startsWith "option<" ||
              port.type.startsWith "json schema " then
            let what := if reaction.body.isSome then s!"code reaction '{reaction.id}'"
              else s!"the deadline handler of '{reaction.id}'"
            throw s!"{what} cannot use port '{port.name}' of type \
              {port.declared.getD port.type}; a body carries int, float, bool, string, path or bytes"
        if reaction.body.isSome && containsName reaction.effects port.name &&
            (port.type.splitOn "string in ").length > 1 then
          throw s!"code reaction '{reaction.id}' cannot write enum port '{port.name}'; \
            generated Rust strings do not enforce enum membership; write it from an agent prompt instead"
    for trigger in reaction.triggers do
      -- A reaction reads its own team's inputs and actions, and the *outputs*
      -- of teams its team instantiated. Reading its own output would be
      -- reading what it is there to write.
      let valid := program.ports.any (fun port =>
        port.name == trigger &&
          (port.kind != .output || port.instance_ != reaction.instance_)) ||
        containsName timerNames trigger
      if !valid then
        if program.ports.any (·.name == trigger) then
          throw s!"'{trigger}' is an output, so nothing in its own team can wait for it; \
            what one task hands to the next is an action, such as `action draft : string`"
        throw s!"unknown input/action dependency '{trigger}'"
    if reaction.body.isNone then
      for name in ← promptReads reaction.prompt do
        let ownState := program.states.any fun var =>
          var.name == name && var.instance_ == reaction.instance_
        if !containsName reaction.triggers name && !ownState then
          -- As the source spelled them, not as instantiation qualified them.
          let unqualify (qualified : String) :=
            if qualified.startsWith s!"{reaction.instance_}." then
              (qualified.drop (reaction.instance_.length + 1)).toString
            else qualified
          throw s!"{unqualify reaction.agent}'s task reads $({unqualify name}), which is \
            neither one of its triggers nor a state of its team"
    for effect in reaction.effects do
      if containsName timerNames effect then
        throw s!"timer '{effect}' cannot be written to; a timer is a trigger"
      -- Its own outputs and actions, or the input of an instance its team
      -- contains directly, as a Lingua Franca reaction writes `inner.in`.
      let contained (inst : String) := program.instances.any fun decl =>
        decl.name == inst && decl.parent == reaction.instance_
      let valid := program.ports.any fun port =>
        port.name == effect &&
          if port.kind == .input then contained port.instance_
          else port.instance_ == reaction.instance_
      if !valid then throw s!"unknown output/action production '{effect}'"
      if program.ports.any (fun port => port.name == effect && port.physical) then
        throw s!"physical action '{effect}' is scheduled from outside the run; a reaction cannot write it"
  for connection in program.connections do
    let source ← match program.ports.find? (·.name == connection.source) with
      | some port => pure port
      | none => throw s!"connection names unknown source port '{connection.source}'"
    let target ← match program.ports.find? (·.name == connection.target) with
      | some port => pure port
      | none => throw s!"connection names unknown target port '{connection.target}'"
    if source.type != target.type then
      throw s!"connection type mismatch from '{connection.source}' to '{connection.target}'"
    if target.physical then
      throw s!"physical action '{connection.target}' is scheduled from outside the run; a connection cannot write it"
    -- An action relaying to a port is a hop with nothing in it: the reaction
    -- that sets the action can write the port itself.
    if source.kind == .action && target.kind != .action then
      let local_ := if connection.target.startsWith s!"{source.instance_}." then
          (connection.target.drop (source.instance_.length + 1)).toString
        else connection.target
      throw s!"connection '{connection.source} -> {connection.target}' relays action \
        '{connection.source}' to {kindName target.kind} '{connection.target}'; \
        write the port directly in the effects of the task or reaction that sets the action \
        (`-> {local_}`) and drop the connection"
    -- An output is a value at this tag for whoever reads it; only a reaction
    -- schedules an action, as in Lingua Franca. Scheduling one from an output
    -- is a hidden relay: trigger on a contained instance's output instead, or
    -- for the team's own output, set the action where the output is written.
    if source.kind == .output && target.kind == .action then
      let local_ (name : String) := if name.startsWith s!"{target.instance_}." then
          (name.drop (target.instance_.length + 1)).toString
        else name
      let src := local_ connection.source
      let fix := if source.instance_ == target.instance_ then
          s!"Set the action in the effects of the task or reaction that writes the output \
            (`-> {src}, {local_ connection.target}`)"
        else
          s!"Trigger a reaction or task on the output instead \
            (`reaction({src}) -> ...` or `task agent({src}) -> ...`)"
      throw s!"connection '{connection.source} -> {connection.target}' schedules action \
        '{connection.target}' from output '{connection.source}'; an output port cannot \
        schedule an action. {fix} and drop the connection"
    -- What the checks above leave with an action at an end targets it
    -- (`retry -> rework after 0`, `input -> action`); refuse those too, so no
    -- connection touches an action: only a reaction schedules one, and
    -- connections link ports, as in Lingua Franca.
    if target.kind == .action then
      let local_ := if connection.target.startsWith s!"{target.instance_}." then
          (connection.target.drop (target.instance_.length + 1)).toString
        else connection.target
      throw s!"connection '{connection.source} -> {connection.target}' targets action \
        '{connection.target}'; actions are scheduled only by reactions, so a connection \
        never has an action at either end. Have the reaction write the action itself (`-> {local_}`; an \
        action written with no fixed delay already lands one microstep later), or connect \
        ports with `after` if a delay is needed, and drop the connection"
    -- A port holds one value per tag. Two connections into it would leave
    -- only the last value carried, and drop the other without a word.
    let sources := program.connections.filter (·.target == connection.target) |>.map (·.source)
    if sources.size > 1 then
      throw s!"port '{connection.target}' has {sources.size} incoming connections \
        ({", ".intercalate sources.toList}); a port takes one, so give each source its own port"
  pure program

/-- `instance.member`. The VM has one flat namespace, so instantiating a team
    is a renaming: everything it declares gains its instance's prefix. -/
private def qualify (instance_ : String) (name : String) : String := s!"{instance_}.{name}"

/-- Parameters are compile-time constants, so they are substituted into the
    prompt here. The runtime resolves `$(…)` against trigger values and has no
    idea a parameter existed. -/
private def substitute (bindings : Array (String × String)) (text : String) : String :=
  bindings.foldl (fun acc binding => acc.replace s!"$({binding.1})" binding.2) text

/-- The runtime matches contract names against the effects a reaction writes,
    and those are qualified, so the contract has to be too. Only declared port
    names are rewritten; `( | ) , ? =` and constants are left alone. -/
private def qualifyContract
    (inst : String) (ports : Array Port) (instances : Array Instance) (contract : String) : String :=
  let portNames := ports.map (·.name)
  -- `inner.brief` names a contained instance's port.
  let contained piece := match piece.splitOn "." with
    | [head, _] => instances.any (·.name == head)
    | _ => false
  String.intercalate " " ((contract.splitOn " ").map fun piece =>
    if portNames.any (· == piece) || contained piece then qualify inst piece else piece)

/-- Likewise for `$(port)` and `$(state)` in a prompt: the runtime looks the
    name up among the trigger values and the instance's state, which are
    qualified. Any spelling is rewritten, `$( port /* note */ )` included. -/
private def qualifyPrompt
    (inst : String) (ports : Array Port) (timers : Array Timer) (reads : Array String)
    (text : String) : Except String String := do
  let named := ports.map (·.name) ++ timers.map (·.name) ++ reads
  let rename name := if named.contains name then qualify inst name else name
  return (← rewriteInterpolations rename "" #[] text.toList).1

private def bindArguments (decl : TeamDecl) (inst : Instance) :
    Except String (Array (String × String)) := do
  if decl.params.size != inst.args.size then
    throw s!"team '{decl.name}' takes {decl.params.size} argument(s), \
      but '{inst.name}' supplies {inst.args.size}"
  (decl.params.zip inst.args).foldlM
    (fun acc (param, arg) => do
      if param.type != literalType arg then
        throw s!"'{inst.name}' passes {literalType arg} to parameter \
          '{param.name}' of type {param.type}"
      pure (acc.push (param.name, literalText arg)))
    (#[] : Array (String × String))

/-- The same binding as a value the generated code can declare. -/
private def boundParams (decl : TeamDecl) (inst : Instance) (path : String) :
    Array ParamVal :=
  (decl.params.zip inst.args).map fun (param, arg) =>
    { name := qualify path param.name, type := param.type, value := arg,
      instance_ := path }

/-- A physical action's source with the team parameters it names replaced by
    what `inst` supplies for them. -/
private def bindSource (decl : TeamDecl) (inst : Instance) (port : String) (source : EventSource) :
    Except String EventSource := do
  let args ← source.args.mapM fun
    | .text value => pure (.text value)
    | .param name =>
        match (decl.params.zip inst.args).find? (·.1.name == name) with
        | some (_, .str value) => pure (.text value)
        | some (param, _) => throw s!"physical action '{port}': {source.name}({name}) takes a \
            string, but parameter '{name}' is {param.type}"
        | none => throw s!"physical action '{port}': {source.name}({name}) names '{name}', which \
            is not a parameter of team '{decl.name}'; quote it if it is the value itself"
  pure { source with args }

/-- Everything one instantiation contributes, its nested instantiations
    included. -/
structure Elaborated where
  agents : Array Agent := #[]
  ports : Array Port := #[]
  timers : Array Timer := #[]
  connections : Array Connection := #[]
  reactions : Array Reaction := #[]
  states : Array StateVar := #[]
  params : Array ParamVal := #[]
  instances : Array InstanceDecl := #[]

private def Elaborated.append (a b : Elaborated) : Elaborated :=
  { agents := a.agents ++ b.agents
    ports := a.ports ++ b.ports
    timers := a.timers ++ b.timers
    connections := a.connections ++ b.connections
    reactions := a.reactions ++ b.reactions
    states := a.states ++ b.states
    params := a.params ++ b.params
    instances := a.instances ++ b.instances }

/-- How deep teams may nest.

    A team that instantiates itself, directly or through another, describes an
    infinite program. Nothing else in the language recurses, so rather than
    tracking the path this stops at a depth no honest program reaches and says
    what it suspects. -/
private def maxNesting : Nat := 32

private partial def elaborateInstance
    (teams : Array TeamDecl) (depth : Nat) (parent : String) (inst : Instance) :
    Except String Elaborated := do
  if depth > maxNesting then
    throw s!"team instantiation nests more than {maxNesting} deep at '{inst.name}'; \
      is a team instantiating itself?"
  let decl ← match teams.find? (·.name == inst.team) with
    | some decl => pure decl
    | none => throw s!"instance '{inst.name}' names unknown team '{inst.team}'"
  let bindings ← bindArguments decl inst
  -- The path from `main` down to here. Qualifying by it rather than by the
  -- instance's own name is the whole of nesting: `b.a.out` and `c.a.out` are
  -- different ports of different copies of the same team.
  let path := if parent.isEmpty then inst.name else s!"{parent}.{inst.name}"
  ensureUnique "instance" (decl.instances.map (·.name))
  let agents := decl.agents.map fun agent =>
    { agent with name := qualify path agent.name, instance_ := path }
  let ports ← decl.ports.mapM fun port => do
    let sources ← port.sources.mapM (bindSource decl inst port.name)
    pure { port with name := qualify path port.name, instance_ := path, sources }
  let timers := decl.timers.map fun timer =>
    { timer with name := qualify path timer.name, instance_ := path }
  let states := decl.states.map fun var =>
    { var with
        name := qualify path var.name, instance_ := path
        sharedBy := var.sharedBy.map (qualify path) }
  -- An endpoint written `a.out` is already the nested instance's local name,
  -- so prefixing the path is all it takes to reach `b.a.out`.
  let connections := decl.connections.map fun connection =>
    { connection with
        source := qualify path connection.source
        target := qualify path connection.target }
  let reactions ← decl.reactions.mapM fun reaction => do
    -- A code body has no prompt to read from.
    let prompt ← if reaction.body.isSome then pure reaction.prompt else
      qualifyPrompt path decl.ports decl.timers
        (reaction.triggers ++ decl.states.map (·.name)) reaction.prompt
    pure { reaction with
        id := qualify path reaction.id
        agent := if reaction.agent.isEmpty then "" else qualify path reaction.agent
        triggers := reaction.triggers.map (qualify path)
        effects := reaction.effects.map (qualify path)
        instance_ := path
        contract := qualifyContract path decl.ports decl.instances reaction.contract
        prompt := substitute bindings prompt
        -- A body names both ports and parameters by their local names, and
        -- the generated Rust binds each. Only a prompt is text to substitute
        -- into.
        body := reaction.body }
  let own : Elaborated :=
    { agents, ports, timers, connections, reactions, states
      params := boundParams decl inst path
      instances := #[{ name := path, team := inst.team, parent, setup := decl.setup }] }
  decl.instances.foldlM
    (fun acc nested => do
      pure (acc.append (← elaborateInstance teams (depth + 1) path nested)))
    own

private def elaborate (programName : String) (teams : Array TeamDecl) (main : Main) :
    Except String Program := do
  ensureUnique "instance" (main.instances.map (·.name))
  let instanceNames := main.instances.map (·.name)
  for connection in main.connections do
    for side in #[connection.sourceInstance, connection.targetInstance] do
      if !containsName instanceNames side then
        throw s!"main connection names unknown instance '{side}'"
  let parts ← main.instances.mapM (elaborateInstance teams 0 "")
  let wired := main.connections.map fun connection =>
    { source := qualify connection.sourceInstance connection.sourcePort
      target := qualify connection.targetInstance connection.targetPort
      delay := connection.delay : Connection }
  let whole := parts.foldl Elaborated.append {}
  pure {
    team := programName
    instances := whole.instances
    agents := whole.agents
    ports := whole.ports
    timers := whole.timers
    connections := whole.connections ++ wired
    reactions := whole.reactions
    states := whole.states
    params := whole.params
  }

/-- `programName` is the fallback when `main` is not named: the source file,
    the way a C binary is named for its file rather than for `main`. A program
    that arrives over the wire has no file, which is why `main` can name
    itself. -/
def parse (programName : String) (tokens : List Token)
    (aliases : Array (String × String) := #[]) : Except String Program := do
  let (teams, tokens) ← parseTeams aliases #[] tokens
  if teams.isEmpty then throw "program declares no team"
  ensureUnique "team" (teams.map (·.name))
  if tokens.isEmpty then
    throw "program has no main block; a program runs instantiated teams, so \
      every program needs 'main { … }'"
  let (main, tokens) ← parseMain tokens
  if !tokens.isEmpty then throw s!"unexpected tokens after main: {reprStr tokens.head?}"
  if main.instances.isEmpty then
    throw "main instantiates no team; a program with no instance has nothing to run"
  validate (← elaborate (main.name.getD programName) teams main)

private def jsonStringArray (values : Array String) : Json :=
  Json.arr (values.map toJson)

private def literalJson : Literal -> Json
  | .int value => toJson value
  | .str value => toJson value
  | .bool value => toJson value

private def renderField (field : String × Json) : String :=
  s!"{(toJson field.1).compress}: {field.2.compress}"

private def instruction (op : String) (fields : List (String × Json) := []) : String :=
  "{" ++ String.intercalate ", " ((("op", toJson op) :: fields).map renderField) ++ "}"

/-- A program's instructions, `begin_plan` to `commit_plan`, each rendered. -/
def instructionTexts (program : Program) : Array String :=
  let begin := instruction "begin_plan" [("team", toJson program.team)]
  let types := program.types.map fun declared =>
    let fields := [
      ("name", toJson declared.name),
      ("type", toJson declared.type)
    ] ++ (match declared.title with
      | some title => [("title", toJson title)]
      | none => []) ++ match declared.description with
      | some description => [("description", toJson description)]
      | none => []
    instruction "define_type" fields
  let instances := program.instances.map fun inst =>
    instruction "declare_instance" ([
      ("name", toJson inst.name),
      ("parent", toJson inst.parent),
      ("team", toJson inst.team)
    ] ++ match inst.setup with
      | some setup => [("setup", toJson setup)]
      | none => [])
  let agents := program.agents.map fun agent =>
    instruction "spawn_agent" ([
      ("instance", toJson agent.instance_),
      ("name", toJson agent.name),
      ("backend", toJson agent.backend)
    ] ++ (match agent.lifetime with
      | some life => [("lifetime", Json.mkObj [
          ("unit", toJson (match life.unit with | .task => "task" | .tag => "tag")),
          ("count", toJson life.count)])]
      | none => [])
      ++ (match agent.model with
        | some model => [("model", toJson model)]
        | none => [])
      -- The vault entry's name, never its value: bytecode is a cache of the
      -- source, and the source holds no secret.
      ++ (if agent.env.isEmpty then [] else [("env", Json.arr (agent.env.map fun var =>
        Json.mkObj ([("name", toJson var.name)] ++ match var.source with
          | .vault id => [("vault", toJson id)]
          | .literal value => [("value", toJson value)])))]))
  let ports := program.ports.map fun port =>
    let fields := [
      ("instance", toJson port.instance_),
      ("kind", toJson (kindName port.kind)),
      ("name", toJson port.name),
      ("type", toJson port.type)
    ] ++ (match port.declared with
      | some declared => [("declared", toJson declared)]
      | none => []) ++ match port.delay with
      | some delay => [("delay", toJson delay)]
      | none => []
    instruction "define_port" (fields ++
      (if port.physical then [("physical", toJson true)] else []) ++
      (if port.sources.isEmpty then [] else
        [("sources", Json.arr (port.sources.map fun source => Json.mkObj [
          ("name", toJson source.name),
          -- Elaboration replaced every parameter by its value.
          ("args", jsonStringArray (source.args.map fun | .text value | .param value => value))]))]) ++
      port.title.toList.map (fun title => ("title", toJson title)))
  let timers := program.timers.map fun timer =>
    instruction "declare_timer" ([
      ("instance", toJson timer.instance_),
      ("name", toJson timer.name),
      ("offset", toJson timer.offset),
      ("period", toJson timer.period)
    ] ++ (if timer.shutdown then [("shutdown", toJson true)] else []))
  let states := program.states.map fun var =>
    instruction "declare_state" ([
      ("instance", toJson var.instance_),
      ("name", toJson var.name),
      ("type", toJson var.type),
      ("initial", literalJson var.initial)
    ] ++ (if var.sharedBy.isEmpty then [] else [("agents", jsonStringArray var.sharedBy)])
      ++ match var.directive with
      | some directive => [("directive", toJson directive)]
      | none => [])
  let params := program.params.map fun param =>
    instruction "declare_param" [
      ("instance", toJson param.instance_),
      ("name", toJson param.name),
      ("type", toJson param.type),
      ("value", literalJson param.value)
    ]
  let connections := program.connections.map fun connection =>
    let fields := [
      ("source", toJson connection.source),
      ("target", toJson connection.target)
    ] ++ match connection.delay with
      | some delay => [("delay", toJson delay)]
      | none => []
    instruction "connect_ports" fields
  let reactions := program.reactions.map fun reaction =>
    let fields := [
      ("instance", toJson reaction.instance_),
      ("id", toJson reaction.id),
      ("agent", toJson reaction.agent),
      ("triggers", jsonStringArray reaction.triggers),
      ("effects", jsonStringArray reaction.effects),
      ("contract", toJson reaction.contract),
      ("prompt", toJson reaction.prompt)
    ] ++ reaction.title.toList.map (fun t => ("title", toJson t)) ++
      reaction.description.toList.map (fun d => ("description", toJson d)) ++ (match reaction.body with
      | some body => [("body", toJson body)]
      | none => []) ++ (match reaction.within with
      | some within => [("within", toJson within)]
      | none => []) ++ (match reaction.handler with
      | some handler => [("deadline_handler", toJson handler)]
      | none => []) ++ match reaction.check with
      | some check => [("check", toJson check)]
      | none => []
    instruction "install_reaction" fields
  let commit := instruction "commit_plan"
  #[begin] ++ types ++ instances ++ agents ++ ports ++ timers ++ states ++ params ++ connections ++
    reactions ++ #[commit]

/-- Version 2 is version 1 with agent lifetimes. A program without one stays
    at 1, byte for byte, so every runtime that ran it still does; a program
    with one is refused by a runtime that would otherwise drop the `lifetime`
    it does not know and keep the conversation the program said to throw
    away. Version 3 adds deadline handlers, on the same terms: a runtime that
    dropped one would fail or skip a tag the program said to handle. Version 4
    adds agents' `env`: a runtime that dropped it would start agents without
    what the program grants them. Version 5 adds physical actions: a runtime
    that dropped `physical` would accept no event, and end the run at once. -/
def bytecodeVersion (program : Program) : Nat :=
  if program.ports.any (·.physical) then 5
  else if program.agents.any (!·.env.isEmpty) then 4
  else if program.reactions.any (·.handler.isSome) then 3
  else if program.agents.any (·.lifetime.isSome) then 2 else 1

private def renderBytecode (version : Nat) (team : String) (instructions : Array String) : String :=
  let rendered := String.intercalate ",\n    " instructions.toList
  "{\n  \"version\": " ++ toString version ++ ",\n  \"team\": " ++ (toJson team).compress ++
    ",\n  \"instructions\": [\n    " ++ rendered ++ "\n  ]\n}\n"

def compile (program : Program) : String :=
  renderBytecode (bytecodeVersion program) program.team (instructionTexts program)

/-- What a string enum schema says: the values, and the `title` and
    `description` it may carry, which are shown to the agent. -/
structure EnumSchema where
  values : Array String
  title : Option String := none
  description : Option String := none
  deriving Repr

/-- External schemas are deliberately restricted to string enums for now.
    Never silently ignore a validation keyword we do not implement. -/
def stringEnumSchema (source : String) : Except String EnumSchema := do
  let schema ← Json.parse source
  let fields ← schema.getObj?
  for (key, _) in fields.toArray do
    if !(["type", "enum", "$schema", "title", "description"].contains key) then
      throw s!"unsupported JSON Schema keyword '{key}'; only string enums are supported"
  if (← schema.getObjValAs? String "type") != "string" then
    throw "only JSON Schema string enums are supported"
  let metadata ← ["$schema", "title", "description"].mapM fun key => do
    if fields.contains key then
      pure (some (← schema.getObjValAs? String key))
    else
      pure none
  let entries ← (← schema.getObjVal? "enum").getArr?
  if entries.isEmpty then throw "a string enum schema must list at least one value"
  let values ← entries.mapM Json.getStr?
  let mut seen : Array String := #[]
  for value in values do
    if seen.contains value then throw s!"duplicate JSON Schema enum value {toJson value}"
    seen := seen.push value
  pure { values, title := metadata[1]!, description := metadata[2]! }

/-- Supported JSON value contracts. Annotations are retained for agents; validation
    keywords outside this subset are errors. References stay inside the imported file. -/
private partial def checkJsonSchema (schema root : Json) (depth : Nat := 0) : Except String Unit := do
  if depth > 64 then throw "JSON Schema nesting exceeds 64 levels"
  let fields ← schema.getObj?
  let kind := (schema.getObjValAs? String "type").toOption.getD ""
  if fields.contains "type" && !(["object", "array", "string", "integer", "number", "boolean", "null"].contains kind) then
    throw s!"unsupported JSON Schema type '{kind}'"
  for (key, value) in fields.toArray do
    match key with
    | "type" | "enum" | "const" | "default" => pure ()
    | "$defs" =>
        for (_, child) in (← value.getObj?).toArray do
          checkJsonSchema child root (depth + 1)
    | "$ref" =>
        let reference ← value.getStr?
        unless reference.startsWith "#/$defs/" do
          throw "only local #/$defs/ references are supported"
        let name := reference.drop 8 |>.toString
        if name.contains '/' || name.contains '%' ||
            ((name.replace "~0" "").replace "~1" "").contains '~' then
          throw s!"invalid local definition reference '{reference}'"
        let definitions ← (← root.getObjVal? "$defs").getObj?
        unless definitions.contains ((name.replace "~1" "/").replace "~0" "~") do
          throw s!"unresolved local definition reference '{reference}'"
    | "anyOf" =>
        let choices ← value.getArr?
        if choices.isEmpty then throw "anyOf must not be empty"
        for child in choices do
          checkJsonSchema child root (depth + 1)
    | "title" | "description" => let _ ← value.getStr?; pure ()
    | "$schema" =>
        let dialect ← value.getStr?
        if !(["https://json-schema.org/draft/2020-12/schema", "https://json-schema.org/draft/2020-12/schema#",
            "http://json-schema.org/draft-07/schema#", "https://json-schema.org/draft-07/schema#",
            "http://json-schema.org/draft-07/schema", "https://json-schema.org/draft-07/schema"].contains dialect) then
          throw s!"unsupported JSON Schema dialect '{dialect}'"
    | "properties" =>
        if kind != "object" then throw "properties requires object type"
        let children ← value.getObj?
        for (name, child) in children.toArray do
          match checkJsonSchema child root (depth + 1) with
          | .ok () => pure ()
          | .error error => throw s!"property '{name}': {error}"
    | "required" =>
        if kind != "object" then throw "required requires object type"
        let mut seen : Array String := #[]
        for entry in (← value.getArr?) do
          let name ← entry.getStr?
          if seen.contains name then throw s!"duplicate required property '{name}'"
          seen := seen.push name
    | "additionalProperties" =>
        if kind != "object" then throw "additionalProperties requires object type"
        if !(value.getBool?).isOk then
          checkJsonSchema value root (depth + 1)
    | "items" =>
        if kind != "array" then throw "items requires array type"
        checkJsonSchema value root (depth + 1)
    | "minItems" | "maxItems" | "minLength" | "maxLength" | "minProperties" | "maxProperties" =>
        let expected := if ["minItems", "maxItems"].contains key then "array"
          else if ["minLength", "maxLength"].contains key then "string" else "object"
        if kind != expected then throw s!"{key} requires {expected} type"
        let n ← value.getNum?
        -- Normalize instead of raising 10 to an untrusted schema exponent.
        let (_, digits, magnitude) := n.normalize
        if n.mantissa < 0 || (n.mantissa != 0 && magnitude < (toString digits).length) then
          throw s!"{key} must be a nonnegative integer"
    | "uniqueItems" =>
        if kind != "array" then throw "uniqueItems requires array type"
        let _ ← value.getBool?
        pure ()
    | "pattern" =>
        if kind != "string" then throw "pattern requires string type"
        let _ ← value.getStr?
        pure ()
    | "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" =>
        if kind != "integer" && kind != "number" then throw s!"{key} requires numeric type"
        let n ← value.getNum?
        if key == "multipleOf" && n.mantissa <= 0 then throw "multipleOf must be positive"
    | _ => throw s!"unsupported JSON Schema keyword '{key}'"
  if fields.contains "enum" then
    let entries ← (← schema.getObjVal? "enum").getArr?
    if entries.isEmpty then throw "enum must not be empty"
    let mut seen : Array Json := #[]
    for value in entries do
      if seen.contains value then throw s!"duplicate JSON Schema enum value {value}"
      seen := seen.push value

private def importedSchema (source : String) : Except String (String × Option String × Option String) := do
  let schema ← Json.parse source
  let fields ← schema.getObj?
  -- Preserve the original bytecode and CLI text input behavior for string enums.
  if (schema.getObjValAs? String "type").toOption == some "string" && fields.contains "enum" &&
      fields.toArray.all (fun (key, _) => ["type", "enum", "$schema", "title", "description"].contains key) then
    let old ← stringEnumSchema source
    pure ("string in " ++ (Json.arr (old.values.map toJson)).compress, old.title, old.description)
  else
    checkJsonSchema schema schema
    pure ("json schema " ++ schema.compress,
      (schema.getObjValAs? String "title").toOption,
      (schema.getObjValAs? String "description").toOption)

/-- Imports precede team declarations. The compiler CLI resolves paths; pure
    callers supply schema contents explicitly, without filesystem access. -/
private partial def parseSchemaImports (acc : Array (String × String)) :
    Parser (Array (String × String))
  | Token.word "type" :: rest => do
      let (name, rest) ← word rest
      if ["bool", "int", "float", "string", "path", "bytes", "list", "option"].contains name then
        throw s!"schema type '{name}' conflicts with a built-in type"
      if acc.any (fun entry => entry.1 == name) then
        throw s!"duplicate schema type '{name}'"
      let (_, rest) ← expectWord "from" rest
      match rest with
      | Token.text path :: rest =>
          if path.isEmpty then throw s!"schema type '{name}' has an empty path"
          let rest := match rest with
            | Token.sym ";" :: tail => tail
            | tail => tail
          parseSchemaImports (acc.push (name, path)) rest
      | _ => throw s!"schema type '{name}' requires a quoted JSON Schema path"
  | rest => pure (acc, rest)

def schemaImports (source : String) : Except String (Array (String × String)) := do
  pure (← parseSchemaImports #[] (← lex source)).1

/-- `within(...)` moved from before the prompt or body to after it. A run
    paused before the move keeps the old placement in its checkpointed
    source, which a mutation must still read: there, the clause is moved to
    where it goes now. -/
private partial def moveLegacyWithin : List Token → List Token
  | Token.sym "->" :: rest => Token.sym "->" :: contract [] [] rest
  | token :: rest => token :: moveLegacyWithin rest
  | [] => []
where
  contract (acc clause : List Token) : List Token → List Token
    | Token.word "within" :: Token.sym "(" :: d :: Token.sym ")" :: rest =>
        contract acc [Token.word "within", Token.sym "(", d, Token.sym ")"] rest
    | body@(Token.text _) :: rest => acc.reverse ++ body :: clause ++ moveLegacyWithin rest
    | body@(Token.code _) :: rest => acc.reverse ++ body :: clause ++ moveLegacyWithin rest
    | token :: rest => contract (token :: acc) clause rest
    | [] => acc.reverse ++ clause

/-- `within(...)` used to need no handler. A run paused before that keeps the
    bare deadline in its checkpointed source, which a mutation must still
    read: there, each one is marked with a word no source can spell. -/
private partial def markBareWithin : List Token → List Token
  | Token.word "within" :: Token.sym "(" :: d :: Token.sym ")" :: rest =>
      let marked := match rest with
        | Token.code _ :: _ => "within"
        | _ => "bare within"
      Token.word marked :: Token.sym "(" :: d :: Token.sym ")" :: markBareWithin rest
  | token :: rest => token :: markBareWithin rest
  | [] => []

def elaborateSourceWithSchemas (programName source : String)
    (schemas : Array (String × String)) (legacyWithin : Bool := false) : Except String Program := do
  let tokens ← lex source
  let tokens := if legacyWithin then markBareWithin (moveLegacyWithin tokens) else tokens
  let (imports, tokens) ← parseSchemaImports #[] tokens
  let types ← imports.mapM fun (name, path) => do
    let contents ← match schemas.find? (fun entry => entry.1 == path) with
      | some (_, contents) => pure contents
      | none => throw s!"schema type '{name}': no contents supplied for '{path}'"
    let (type, title, description) ← match importedSchema contents with
      | .ok schema => pure schema
      | .error error => throw s!"schema type '{name}' from '{path}': {error}"
    pure { name, type, title, description : SchemaType }
  let aliases := types.map fun declared => (declared.name, declared.type)
  let program ← parse programName tokens aliases
  pure { program with types }

def compileSourceWithSchemas (programName source : String)
    (schemas : Array (String × String)) : Except String String :=
  compile <$> elaborateSourceWithSchemas programName source schemas

def compileSource (programName : String) (source : String) : Except String String :=
  compileSourceWithSchemas programName source #[]

/-! ## Mutation

A running program changed into another is bytecode too: the diff between the
two, as instructions. Both programs arrive as source and are compiled here;
the plan is what turns the first's bytecode into the second's.
-/

/-- A declaration's key: what pairs it with its counterpart in the other
    program. -/
private def declarationKey (instruction : Json) : Option Mutation.Key :=
  let field (name : String) := (instruction.getObjValAs? String name).toOption.getD ""
  match field "op" with
  | "define_type" => some (.type, field "name")
  | "declare_instance" => some (.inst, field "name")
  | "spawn_agent" => some (.agent, field "name")
  | "define_port" => some (.port, field "name")
  | "declare_timer" => some (.timer, field "name")
  | "declare_state" => some (.state, field "name")
  | "declare_param" => some (.param, field "name")
  | "connect_ports" => some (.connection, s!"{field "source"} -> {field "target"}")
  | "install_reaction" => some (.reaction, field "id")
  | _ => none

/-- The instance a declaration belongs to; an instance belongs to itself. -/
private def declarationOwner (instruction : Json) : Option String :=
  let field (name : String) := (instruction.getObjValAs? String name).toOption.getD ""
  match field "op" with
  | "declare_instance" => some (field "name")
  | "spawn_agent" | "define_port" | "declare_timer" | "declare_state" | "declare_param"
  | "install_reaction" => some (field "instance")
  | _ => none

/-- The plan that turns program `old` into program `new`.

    The plan itself is `Mutation.plan` and its bytecode `Mutation.emit`, both
    proved correct in `Mutation.lean`; this keys both programs' declarations
    and prints what they produce. Which declarations are replaced outright is
    the one choice made here: an instance whose team, parent or arguments
    changed is a different instance under the same name, so it and everything
    in it is replaced. -/
def compileDiff (old new : Program) : Except String String := do
  let team := old.team
  let version := bytecodeVersion new
  if team != new.team then
    throw s!"a mutation keeps the program's main: the old program is '{team}', \
      the new program is '{new.team}'"
  let parse (program : Program) := (instructionTexts program).mapM fun text => do
    pure (text, ← Json.parse text)
  let old := (← parse old).map (·.2)
  let new ← parse new
  let keyed (instructions : Array Json) : List (Mutation.Key × Json) :=
    instructions.toList.filterMap fun instruction =>
      (declarationKey instruction).map (·, instruction)
  let olds := keyed old
  let news := keyed (new.map (·.2))
  let decls (table : List (Mutation.Key × Json)) : Mutation.Program :=
    table.map fun (key, instruction) => { key, body := instruction.compress }
  let oldDecls := decls olds
  let newDecls := decls news
  -- What the proof assumes, and what verified bytecode guarantees.
  unless (Mutation.keys oldDecls).Nodup do throw "the old program declares something twice"
  unless (Mutation.keys newDecls).Nodup do throw "the new program declares something twice"
  let lookup (table : List (Mutation.Key × Json)) (key : Mutation.Key) :=
    (table.find? (·.1 == key)).map (·.2)
  let differs (key : Mutation.Key) :=
    (lookup olds key).map (·.compress) != (lookup news key).map (·.compress)
  let replaced : List String := (olds ++ news).filterMap fun (key, instruction) =>
    let inst := (declarationOwner instruction).getD ""
    let both := (lookup olds (.inst, inst)).isSome && (lookup news (.inst, inst)).isSome
    if both && (key.1 == .inst || key.1 == .param) && differs key then some inst else none
  let forced (key : Mutation.Key) : Bool :=
    match (lookup olds key).orElse fun _ => lookup news key with
    | some instruction => (declarationOwner instruction).any fun inst =>
        replaced.any fun r => inst == r || inst.startsWith (r ++ ".")
    | none => false
  let render : Mutation.Instr -> Except String String
    | .removal op name => do
      let some kind := Mutation.removalKind op | throw s!"no removal '{op}'"
      let some removed := lookup olds (kind, name) | throw s!"nothing to remove at '{name}'"
      let field (name : String) := toJson ((removed.getObjValAs? String name).toOption.getD "")
      pure <| instruction op <| match kind with
        | .connection => [("source", field "source"), ("target", field "target")]
        | .reaction => [("id", field "id")]
        | _ => [("name", field "name")]
    | .declare d => match new.find? (fun (_, j) => declarationKey j == some d.key) with
      | some (text, _) => pure text
      | none => throw s!"nothing to declare at '{d.key.2}'"
    | .update d => match new.find? (fun (_, j) => declarationKey j == some d.key) with
      | some (text, _) =>
        pure ("{\"op\": \"update_reaction\"" ++
          (text.drop "{\"op\": \"install_reaction\"".length).toString)
      | none => throw s!"nothing to update at '{d.key.2}'"
  let body ← ((Mutation.plan forced oldDecls newDecls).map Mutation.emit).mapM render
  pure (renderBytecode version team
    ((#[instruction "begin_mutation" [("team", toJson team)]] ++ body.toArray).push
      (instruction "commit_plan")))

def compileDiffSourcesWithSchemas
    (oldName oldSource : String) (oldSchemas : Array (String × String))
    (newName newSource : String) (newSchemas : Array (String × String)) :
    Except String String := do
  -- The old program is a paused run's checkpointed source, possibly from
  -- before `within` moved after the prompt or needed a handler.
  let old ← (elaborateSourceWithSchemas oldName oldSource oldSchemas (legacyWithin := true)).mapError (s!"old program: {·}")
  compileDiff old (← elaborateSourceWithSchemas newName newSource newSchemas)

end Omar
