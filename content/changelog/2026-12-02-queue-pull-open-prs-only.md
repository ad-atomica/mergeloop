---
title: Queueing a merged or closed PR is refused, and a stack lists by its top PR
kind: fixed
pr: https://github.com/agent-labs-dev/mergeloop/pull/379
---

`queue_pull` on a PR that is already merged or closed now says so instead of answering "Queued.". A PR merged on GitHub while it was queued is recorded as merged outside MergeLoop: `mergeloop` reports it merged rather than taken out of the queue, and it does not count among MergeLoop's own merges in the stats.

In `list_queue`, a stack's `number` is now its top PR and `stack_id` is GitHub's id of the stack, which is no PR. `pull_status` names that id `stack.id`.
