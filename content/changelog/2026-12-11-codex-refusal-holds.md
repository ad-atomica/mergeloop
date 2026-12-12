---
title: An OpenAI agent the provider refuses counts as unavailable, not as a failed fix
kind: fixed
pr: 8
---

When OpenAI refuses an agent run before the agent does any work, because of its key, quota, rate limit or an outage, MergeLoop now treats it as the agent being unavailable, as it already did for Claude. A PR getting ready waits and the agent tries again; in the queue the job runs again, and if the provider keeps refusing, the PR leaves the queue saying the agent could not run, not that its fix failed.
