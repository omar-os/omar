import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { insertStep, locateStep, replacePrompt, replaceStep } from '../app/lib/step-source.ts';
import { applyDiagramEvent } from '../app/lib/protocol.ts';
import { taskCopy, shortTaskText } from '../app/lib/task-copy.ts';
const snapshot = JSON.parse(readFileSync(new URL('./fixtures/diagram-snapshot.v1.json', import.meta.url)));
const program = `team ReviewFlow[planner:Codex, reviewer:Codex] {
 input request:string
 output result:string
 action plan:string
 action critique:string
 /* task fake() -> result "fake" /* nested */ */
 task planner(request) -> plan "Use $(request). A \\"quoted\\" word and prompt text."
 task reviewer(plan) -> critique "Inspect $(plan)." within(30s)
 task planner(critique) -> result "Return $(critique)."
}
main ReviewFlow { flow = ReviewFlow() }`;

test('step spans distinguish repeated agents, deadlines, comments and escaped quotes', () => {
 const steps = snapshot.reactions.map(reaction => locateStep(program, snapshot, reaction));
 assert.ok(steps.every(Boolean));
 assert.equal(steps[0].prompt, 'Use $(request). A "quoted" word and prompt text.');
 assert.equal(steps[1].contract, 'critique');
 const changed = replaceStep(program, steps[1], { backend:'ClaudeCode', prompt:'Check "the plan" at C:\\work', triggers:['plan','request'], contract:'critique?' });
 const edited = locateStep(changed, snapshot, snapshot.reactions[1]);
 assert.equal(edited.backend, 'ClaudeCode');
 assert.equal(edited.prompt, 'Check "the plan" at C:\\work');
 assert.deepEqual(edited.triggers, ['plan','request']);
 assert.equal(edited.contract, 'critique?');
 assert.match(changed, /within\(30s\)/);
 assert.equal(locateStep(changed, snapshot, snapshot.reactions[0]).prompt, steps[0].prompt);
 assert.equal(locateStep(changed, snapshot, snapshot.reactions[2]).prompt, steps[2].prompt);
});

test('inserting before a task rewires only its prompt and keeps its metadata and deadline', () => {
 const annotated = program.replace('task reviewer', '// @title Inspect\n task reviewer');
 const step = locateStep(annotated, snapshot, snapshot.reactions[1]);
 const result = insertStep(annotated, step, 'checked', 'Verify "facts".');
 assert.ok(result.includes('action checked:string\n task reviewer(plan) -> checked "Verify \\"facts\\".\n$(plan)"'));
 assert.ok(result.includes('// @title Inspect\n task reviewer(checked) -> critique "Inspect $(checked)." within(30s)'));
 assert.ok(result.endsWith(annotated.slice(step.promptSpan.end)));
 assert.throws(() => insertStep(program, step, 'bad name', 'Check'), /Use a name/);
});

test('qualified reaction names select the correct team definition', () => {
 const reaction = {...snapshot.reactions[0], name:'flow.reaction.0'};
 const source = 'team Unrelated[a:Web] { input x:string output y:string task a(x) -> y "Unrelated" }\n'+program;
 assert.equal(locateStep(source, snapshot, reaction).prompt, 'Use $(request). A "quoted" word and prompt text.');
});

test('unsupported or ambiguous source remains for the source editor', () => {
 assert.equal(locateStep(program.replace('"Inspect $(plan)."','{= println!("hi"); =}'), snapshot, snapshot.reactions[1]), null);
 assert.equal(locateStep(program, snapshot, {...snapshot.reactions[0], name:'reaction.99'}), null);
 assert.equal(locateStep(program, snapshot, {...snapshot.reactions[0], agent:'agent::unknown'}), null);
});

test('prompt-only save preserves adjacent Rust and the other role configuration', () => {
 const body = 'reaction(plan) -> critique {= /* nested /* =} */ */ let s = r#"=}"#; critique = Some(s.into()); =}';
 const mixed = program.replace('task reviewer(plan) -> critique "Inspect $(plan)." within(30s)', body)
   .replace('"Return $(critique)."', '"""\n    Return $(critique).\n    Add a "quote".\n    """');
 assert.equal(locateStep(mixed, snapshot, snapshot.reactions[1]), null);
 const last = locateStep(mixed, snapshot, snapshot.reactions[2]);
 assert.equal(last.prompt, 'Return $(critique).\nAdd a "quote".');
 const edited = replacePrompt(mixed, last, 'Use $(critique).\nReview "again".');
 assert.equal(edited.slice(0, last.promptSpan.start), mixed.slice(0, last.promptSpan.start));
 assert.equal(locateStep(edited, snapshot, snapshot.reactions[2]).prompt, 'Use $(critique).\nReview "again".');
 assert.ok(edited.includes(body));
});

test('a completion check after the prompt is neither the prompt nor lost by an edit', () => {
 // `//` and quotes inside the block are bash, not comments or prompts.
 const block = '{=bash\n    curl -fsS http://localhost/ok | grep -q "ok"\n=}';
 const checked = program.replace('"Inspect $(plan)."', `"Inspect $(plan)." check ${block}`);
 const step = locateStep(checked, snapshot, snapshot.reactions[1]);
 assert.equal(step.prompt, 'Inspect $(plan).');
 const changed = replaceStep(checked, step, { backend:'Codex', prompt:'Look again', triggers:['plan'], contract:'critique' });
 assert.ok(changed.includes(`"Look again" check ${block}`), changed);
});

test('a check_completed event sets the latest check on its reaction', () => {
 const target = snapshot.reactions[1];
 const event = { kind: 'check_completed', tag: null, payload: { reaction: target.id, outcome: 'failed', exit_code: 2 } };
 const next = applyDiagramEvent(snapshot, event);
 assert.deepEqual(next.reactions[1].check, { passed: false, exit_code: 2 });
 assert.equal(next.reactions[0].check, undefined);
 const passed = applyDiagramEvent(next, { ...event, payload: { ...event.payload, outcome: 'passed', exit_code: 0 } });
 assert.deepEqual(passed.reactions[1].check, { passed: true, exit_code: 0 });
});

test('a new tag clears each reaction check along with its status', () => {
 const checked = applyDiagramEvent(snapshot, { kind: 'check_completed', tag: null, payload: { reaction: snapshot.reactions[1].id, outcome: 'failed', exit_code: 2 } });
 assert.equal(checked.reactions[1].status, 'idle');
 const next = applyDiagramEvent({ ...checked, timers: [] }, { kind: 'tag_advanced', tag: { timestamp: 1, microstep: 0 }, payload: { ports: {}, lag: 0 } });
 assert.equal('check' in next.reactions[1], false);
});

test('an agent lifetime is kept when its step backend is edited', () => {
 const timed = program.replace('planner:Codex', 'planner:Claude per 5 tasks');
 const step = locateStep(timed, snapshot, snapshot.reactions[0]);
 assert.equal(step.backend, 'Claude');
 const changed = replaceStep(timed, step, { backend:'ClaudeCode', prompt:step.prompt, triggers:step.triggers, contract:step.contract });
 assert.match(changed, /planner:ClaudeCode per 5 tasks/);
});

test('an agent model is kept when its step backend is edited', () => {
 const modelled = program.replace('planner:Codex', 'planner:Claude(model = "claude-haiku-5-5") per 5 tasks');
 const step = locateStep(modelled, snapshot, snapshot.reactions[0]);
 const changed = replaceStep(modelled, step, { backend:'Codex', prompt:step.prompt, triggers:step.triggers, contract:step.contract });
 assert.match(changed, /planner:Codex\(model = "claude-haiku-5-5"\) per 5 tasks/);
});

test('editing task configuration preserves metadata and the other steps', () => {
 const metadata = '// @title Review campaign script\n // @desc Inspect the prompt, identify gaps, and return a critique.';
 for (const deadline of ['', 'within(30s)']) {
  const source = program.replace('within(30s)', deadline).replace('task reviewer', `${metadata}\n task reviewer`);
  const step = locateStep(source, snapshot, snapshot.reactions[1]);
  assert.equal(step.prompt, 'Inspect $(plan).');
  assert.equal(step.contract, 'critique');
  const changed = replaceStep(source, step, {...step, prompt:'Review $(plan) carefully.', contract:'critique?'});
  assert.ok(changed.includes(metadata));
  // The deadline follows the prompt and survives its edit.
  if (deadline) assert.ok(changed.includes('"Review $(plan) carefully." within(30s)'), changed);
  const edited = locateStep(changed, snapshot, snapshot.reactions[1]);
  assert.equal(edited.prompt, 'Review $(plan) carefully.');
  assert.equal(edited.contract, 'critique?');
  assert.equal(locateStep(changed, snapshot, snapshot.reactions[0]).prompt, locateStep(program, snapshot, snapshot.reactions[0]).prompt);
 }
});

test('task copy is shared without exposing identifiers as descriptions', () => {
 const reaction = snapshot.reactions[0];
 const agent = snapshot.agents.find(agent => agent.id === reaction.agent);
 assert.deepEqual(taskCopy({...reaction, title:' Prepare reel content ', description:' Research, write and narrate the story. '}, agent), {
  title:'Prepare reel content', description:'Research, write and narrate the story.'
 });
 assert.equal(taskCopy(reaction, agent).title, 'Draft a release plan for request');
 assert.match(taskCopy(reaction, agent).description, /five numbered steps/);
 assert.equal(shortTaskText('Render and review reel', 12), 'Render and…');
 assert.equal(shortTaskText('Render\n  reel', 20), 'Render reel');
 assert.equal(shortTaskText('🎬🎬🎬', 2), '🎬…');
});


test('legacy code and manual steps describe known behavior without agent placeholders', () => {
 const code = {...snapshot.reactions[0], prompt:undefined, agent:'agent::', triggers:['port::route.evidence'], effects:['port::route.approved','port::route.rejected']};
 const copy = taskCopy(code);
 assert.equal(copy.title, 'Produce approved and rejected');
 assert.match(copy.description, /Uses evidence/);
 assert.match(copy.description, /May produce approved and rejected/);
 assert.doesNotMatch(copy.description, /confidence|0.95|automatically approves/);
 const manual = taskCopy({...code, prompt:'Review the draft.'}, {backend:'Web'});
 assert.match(manual.title, /Request human response/);
 assert.match(manual.description, /Waits for a person/);
});

test('editing instructions clears stale copy while backend-only changes preserve it', () => {
 const source = program.replace('task reviewer', '// @title Review campaign script\n // @desc Inspect the draft and return a critique.\n task reviewer');
 const step = locateStep(source, snapshot, snapshot.reactions[1]);
 const backendOnly = {backend:'ClaudeCode', prompt:step.prompt, contract:step.contract, triggers:step.triggers};
 assert.match(replaceStep(source, step, backendOnly), /@title Review campaign script/);
 const changed = replaceStep(source, step, {...backendOnly, prompt:'Translate the plan into French.'});
 assert.doesNotMatch(changed, /@title|@desc/);
 assert.equal(locateStep(changed, snapshot, snapshot.reactions[1]).prompt, 'Translate the plan into French.');
});

test('prompt-only edits invalidate stale annotations without changing wiring', () => {
 const source = program.replace('task reviewer', '// @title Review the plan\n // @desc Review the plan for missing requirements.\n task reviewer');
 const step = locateStep(source, snapshot, snapshot.reactions[1]);
 const changed = replacePrompt(source, step, 'Translate $(plan) into French.');
 assert.doesNotMatch(changed, /@title|@desc/);
 const edited = locateStep(changed, snapshot, snapshot.reactions[1]);
 assert.equal(edited.prompt, 'Translate $(plan) into French.');
 assert.deepEqual(edited.triggers, step.triggers);
 assert.equal(edited.contract, step.contract);
 assert.equal(replacePrompt(source, step, step.prompt), source);
});
