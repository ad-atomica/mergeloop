---
title: A conflict no longer holds up the PRs behind it
kind: improved
pr: https://github.com/agent-labs-dev/mergeloop/pull/200
---

When a PR at the head of the queue conflicts with its base branch, it goes back to **Getting ready** for the agent to resolve, and keeps its place. The PRs behind it go on in the meantime.
