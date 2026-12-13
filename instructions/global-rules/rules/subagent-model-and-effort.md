## Subagent model and effort

Whether a task needs subagents at all is the session's call, even when the user says "use subagents if it helps": none, one or several are all fine answers.

What uses up a plan's limits is the model and the count. A subagent otherwise reuses the session's model and effort, often the largest at high effort. So every subagent you start gets the model and effort from your agent's column of this table: Claude Code's Agent tool (or `agent()` in a workflow) takes `model` and `effort`, Codex's `spawn_agent` takes `model` and `reasoning_effort`, and Antigravity's `swarm` `add` takes `model`, whose name carries the effort. This is the user's standing instruction for both, and it counts as the user asking for a model where a tool would otherwise keep yours. A subagent you start on another agent takes that agent's column. When the user, a brief, a skill or a project's AGENTS.md or CLAUDE.md names a model or effort for that work, use theirs instead.

| The subagent's work | Claude Code | Codex | Antigravity |
|---|---|---|---|
| Finding, listing or reading files, pages or docs and reporting what's there; running commands and reporting output; counting | `haiku`, `low` | `gpt-6-luna`, `low` | `gemini-4-neon-low` |
| Reading and sorting or summarising (audits, "which of these are stale"); following written steps exactly; checking output against a spec; routine edits from a clear brief | `sonnet`, `medium` | `gpt-6-luna`, `medium` | `gemini-4-neon-medium` |
| Writing or changing code, skills or docs that needs design judgement; reviewing for bugs; research that weighs conflicting sources | `sonnet`, `high` | GPT-6 Sol, `high` | `gemini-4-neon-high` |
| Work whose result must match a real session on the largest model (timing or behaviour tests of a skill), or hard design and debugging where a weaker answer would cost more rounds than it saves | `opus`, `high`, or the level the test imitates | The largest GPT-6 model listed, `high` | `gemini-4-neon-high` |

- When a model named here isn't in your tool's list, use the closest one it lists in size, newest first, with the same effort.
- When the work fits two rows, pick the cheaper one. If a subagent's result comes back thin or wrong, rerun that one subagent a row up.
- An agent type whose definition sets its own model keeps that model unless the work needs a different row; still pass the effort.
- Don't repeat a run that will come out the same.
- How many to start is the session's call up to 10 for one task, at most 5 of them on the last row's model. Before starting more, or any test run that starts agent sessions (even a cheap one on a small model), ask first, saying how many, on which model and why.
- Briefs for other sessions needn't repeat this table; name a model or effort only when the work needs another.
