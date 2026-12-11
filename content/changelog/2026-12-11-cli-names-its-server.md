---
title: The mergeloop command talks only to the server you name
kind: improved
pr: 6
---

Set `MERGELOOP_URL` to your MergeLoop server's URL before running `mergeloop`. Without it, the command stops and says so, so your GitHub token never goes to a server you didn't choose.

A `mergeloop` installed before this change still falls back to mergeloop.ai. If `mergeloop --help` says `Default https://mergeloop.ai`, install it again from `ad-atomica/mergeloop`.
