# Instructions for agents

## Nothing left pending

Nothing in this project is left for later, neither at the end of a task nor ever:

- Whatever comes up while you work (a failing test, dead code, a review comment, outdated documentation, a risk) is fixed in the same change, even if it predates the task or came from another session. "It was already like that", "out of scope", "later" or "noted in the summary" are not reasons to leave it.
- Before finishing: tests on macOS and on Linux arm64 (Docker, see `docs/development.md`) pass, clippy and `cargo fmt` are clean, and the change is committed.
- Ask only when the fix needs a product decision that cannot be inferred; then ask at once and settle it in the same change.

## Local instructions

Settings of this machine (`.env`, see `.env.example`) and instructions for one maintainer's own setup, such as deploying to a particular device, live in the git-ignored `.env` and `CLAUDE.local.md`. Read `CLAUDE.local.md` when it exists and follow it too.
