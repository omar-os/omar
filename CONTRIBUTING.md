# Contributing

Rules for every contributor, human or agent. Agents also follow [AGENTS.md](AGENTS.md).

## Design principles

OMAR's philosophy, collected so PRs need less back-and-forth. When a design question comes up, check here first; when a review settles one, add it here.

- **`.omar` source is canonical; bytecode is a cache.** The source is the program of record; bytecode can always be rebuilt from it. So checkpoints keep the source and rollback restores it; editor diffs compare against the source the run executes, never bytecode; operators review `.omar` changes, not instructions.
- **Keep the language stable.** Changes to `lang/spec.md` affect every user, tool and existing program, so don't change it arbitrarily, e.g. the production contract or the timing semantics based on logical time. Constructive changes are welcome; the PR should explain why the change is worth it.
- **Build on proven designs.** Prefer new language features grounded in practice from successful languages (Java, Python, C++, Rust), and cite the precedent in the PR. Novel designs are welcome too when the reason is compelling.
- **Design the language around the runtime, not the UI.** Mission Control is a replaceable shell over the runtime's API. Language constructs name runtime concepts, never UI ones: a button is one caller of an API, not something a program declares.

## Repository

1. No documentation in the repo: no `docs/` folder, no new Markdown files. Docs drift out of date; user documentation lives on [omar.rs](https://omar.rs), built separately. Exceptions: top-level `README.md`, `lang/spec.md`, `prompts/`, and these contributor files. Explain code in comments, `--help` text and test names, which change with the code. Explain changes in PR descriptions.
2. No binary files (images, GIFs, videos, archives, builds). Site assets go in the [omar.rs repo](https://github.com/omar-os/omar.rs); PR screenshots and videos go on a `pr-assets/<branch>` branch (rule 9).
3. Never commit secrets. Keys go in GitHub repository secrets or `sbx secret`, never in files.
   Same for personal information: no user's or contributor's real name, email, domain, IP, hostname or account in code, tests, commits, PR descriptions or evidence. Use generic placeholders (`omar.example.com`, `203.0.113.10`, `alice`) and redact screenshots.
4. Justify each new dependency in the PR description. Keep the minimum supported Rust version (1.89, checked in CI).

CI's `Repository Rules` job enforces 1 and 2 on files a change adds.

## Branches and PRs

5. Never push to `main`. Branch off `main` for each PR; don't pile unrelated changes onto an existing branch.
6. For a major feature, push a branch and open a PR so CI runs.
7. Stacked PR: target the parent PR's branch and start the description with "Stacked on #N".
8. When pushing new commits to an open PR, update its description to match.
9. Show the change working. Every PR description has both sections, no exceptions:
   - **Evidence**: a GIF of 60 seconds or less for each distinct UI or multi-step feature, embedded in the PR description; a screenshot or terminal output for a CLI. UI changes also show a phone-width screenshot (rule 18). Show the starting state, action, and observable result; split unrelated features into separate GIFs. Record against the real system (real `omar up`, `omarc`, assistant; not test fakes) at the PR's latest commit; re-record when a push changes what it shows.
   - **Try it by hand**: copy-pasteable steps from a clean checkout: build commands; input files in full (the complete `.omar` programs, not "a program with a timer"); each command with its expected output; one failure case where it matters (e.g. a rejected change).

   No visible change (refactors, tests only): Evidence is the relevant test's output (failing before, passing after, for a bug fix); Try it by hand is the command that runs it. CI shows tests pass; this shows the feature does what the PR says, checkable in minutes. Recording: speed up waits in longer flows and label them "(sped up)"; captions never cover what they describe. Put assets on an orphan `pr-assets/<branch>` branch, linked via `raw.githubusercontent.com`. Link the implementation PR to its project issue through Development; use a closing keyword only when that PR completes the issue's scope.
10. Format code before pushing.
11. Squash commits when merging.
12. Keep writing concise, to the point where grammar can be sacrificed: README, comments, PR descriptions. Human-readable, not essays.
13. A PR that fixes an issue links it in its description (`Fixes #N`), so merging closes it. No issue yet: open one first.

## Tests and CI

14. Every feature comes with a test, and every test runs in CI.
15. When CI fails, find out why and iterate until it passes.
16. Flaky tests: if a re-run passes, say so in the PR and open an issue for the flake. Don't just re-run.
17. Once CI passes, have the coding agent that helped write the PR review it (e.g. Claude Code `/code-review`, `codex review`). Address its findings judiciously; say in the PR description what it found and what changed.

## UI

18. Every UI feature works on mobile: check a phone-width viewport (~390px) for layout, overflow and touch targets (≥44px); show it in the PR's Evidence.
