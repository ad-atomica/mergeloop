---
title: A pull request too large to review says so at once
kind: fixed
pr: https://github.com/agent-labs-dev/mergeloop/pull/400
---

A pull request that changes more than 150 files now fails the agent review straight away, saying to split it or have a person review it. Before, the agent ran out of turns or time on it, and the review was retried until it gave up with no useful reason. A review refused for a fork is no longer retried either.
