# AGENTS.md

This file provides guidance to coding agents (Claude Code reads it through `CLAUDE.md`, Codex directly) when working with
code in this repository. Read [README.md](README.md) first: it explains what the agent does and how to build it.

- **This repository is public:** nothing in it, including comments and commit messages, may reveal anything internal. The
  README is for customers: what runs on their VMs, and why it is safe.
- **Commit and push only when asked:** a push to `main` that changes the agent publishes a release.
- **Hold as little as possible:** the agent runs next to the code of strangers. Don't send the console anything it could use
  to act as a job, and don't log anything secret: the logs of public repositories are public.
- **A failing cache must not fail the job:** when in doubt, answer that there is no entry.
- **Unsafe code is forbidden,** and warnings of the compiler and Clippy are errors.
- **Comments explain why,** not what the code does.
- **Dates are `YYYY-MM-DD`.**
- **Workflows only use GitHub's own actions** (`actions/*`). Others could be changed by whoever controls their tags.
