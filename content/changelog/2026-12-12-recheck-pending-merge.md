---
title: A retargeted PR waits for the right queue after a restart
kind: fixed
---

When MergeLoop restarts during a merge, it checks the PR’s current destination before trying again. A PR retargeted to a branch without a queue stays on hold.
