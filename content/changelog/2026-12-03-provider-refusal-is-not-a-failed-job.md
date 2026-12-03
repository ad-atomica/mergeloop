---
title: A provider that refuses a job ejects it as unavailable and leaves it uncounted
kind: fixed
---

When the AI provider refuses a job before the model does any work, because of its key, account, credit, rate limit or an outage, the PR is ejected with an `agent-unavailable` reason that names the provider's message, and the job is not counted against a public repository's fair use. A provider error after the model has already worked is still a failed, counted job.
