---
title: A passing commit status can no longer hide a failed check
kind: fixed
---

When a check run and a commit status share a name, both must pass for that name to clear the queue’s checks. This applies whether the branch requires that name or the queue checks everything.
