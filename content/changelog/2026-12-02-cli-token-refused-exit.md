---
title: The CLI exits 3 when the server does not take your GitHub token
kind: fixed
---

When `mergeloop` is refused its GitHub token, it reads the token again from `MERGELOOP_TOKEN`, your sign-in or `gh` and tries once more with a new one. If the server still does not take it, the command prints one sentence and exits 3, whether the refusal came at the first call or while waiting on a PR, so a wrapper can mint a new token and run it again. It no longer exits 0 or 2 with another sentence.
