---
title: The queue no longer waits on unrelated workflows
kind: fixed
pr: https://github.com/agent-labs-dev/mergeloop/pull/394
---

A deploy waiting for approval, or a job in an unrelated workflow, no longer holds a PR in the queue once its required checks have passed or failed. A merge that GitHub refuses because a required check started again now waits for that check instead of ejecting the PR, and a failed check is judged after its own workflow finishes running again.
