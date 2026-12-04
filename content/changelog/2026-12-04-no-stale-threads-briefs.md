---
title: The CLI no longer repeats a threads brief you already worked
kind: fixed
---

After you resolve a review's threads and push, `mergeloop <repo>#<n> --after <id>` waits for the next need instead of handing back the same "review threads hold the PR" brief under a new id.
