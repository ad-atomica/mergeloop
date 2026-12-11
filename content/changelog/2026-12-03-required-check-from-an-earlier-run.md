---
title: A required check that passed in an earlier CI run counts
kind: fixed
pr: https://github.com/agent-labs-dev/mergeloop/pull/395
---

When CI ran twice on a PR's head and the later run skipped a required job, MergeLoop ignored the earlier run that passed it and failed the PR with "required checks never reported". Each required check now counts its newest result on the head, whichever run reported it, as GitHub does.
