---
title: Queueing a PR no longer drops its priority
kind: fixed
pr: https://github.com/agent-labs-dev/mergeloop/pull/390
---

A PR that got `mergeloop` and `mergeloop:priority` together lost the priority label seconds later, when the agent queued it with `queue_pull` and no `priority`. `queue_pull` now changes priority only when `priority` is given: `true` puts the PR at the front, `false` takes it off, and leaving it out keeps what the PR has.
