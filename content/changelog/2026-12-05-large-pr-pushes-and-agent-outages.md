---
title: Pushes on an approved large pull request are reviewed, and an agent outage says so
kind: fixed
pr: https://github.com/agent-labs-dev/mergeloop/pull/406
---

A commit pushed on top of an approved pull request is reviewed on its own again, also when the pull request changes more than 150 files in all: only the files of the new commits count toward the limit. Retrying a review the agent refused now says why instead of failing with an internal error, and a pull request whose agent cannot run, as when its key is out of credit, shows that as its hold.
