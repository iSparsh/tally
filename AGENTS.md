# AGENTS.md

## Codebase rules

1. Use conventional commits.
2. Always use cargo cli tools instead of editing lockfiles by hand.
3. Accompany all design/UI PRs with screenshots. Review the renders before shipping. Add more images at the end for large fixes.
4. Conversations with agents will have terminologies and in-context verbiage used. When leaked into codebase or design, it is called meta commentary. Having meta commentary is bad design as a fresh user will have no such context. Always prefer show-dont-tell philosophy. When things must be written, prefer simple words.
5. Do not write code comments, markdown files, short explainers ANYWHERE in the codebase. The code is your proof, not documents.
6. Do not write tautological tests to ensure an edit landed, or to keep a decision durable. Once again, executing code is the proof of work.
7. When writing files, designing UIs, or managing features, it is always better to have variables inherited from a sensible location, or if there are file-specific variables, they should be near the top of the file. This allows us to modify things at once, instead of hunting for code later.
8. Make sure you're on the latest stable Rust version.

## Design

1. The Rune kit decides the look. Colors, type, radius, elevation, and motion come from `style::kit()`, and use 4pt (or consistent variable) alignment
2. Kit components first; one helper per job. At most one accent/Submit action per screen; states aren't actions; danger only for destructive confirmation. One to three common actions, rest in overflow, destructive last.
3. Show, don't tell. Use tooltips, one short sentence or shortcuts to describe events that have them. Real tabs, collapsible sidebar sections, shortcuts for keyboard and common gestures for mouse and trackpad.
4. No slop: no gradients, glass blur, glow, pulsing telemetry, card inception, marketing copy, or `01 // SECTION` eyebrows. If a choice only shows off the maker, delete it.
5. Make error states explicit in a notification card inside the app instead of a hidden label or printing something out.
