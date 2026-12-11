---
title: A review that runs out of time or turns fails at once and says why
kind: fixed
pr: https://github.com/agent-labs-dev/mergeloop/pull/406
---

A review that reaches its time or turn limit fails on its first try instead of running again, and the pull request shows which limit it reached. A later push reviewed on the same budget fails the same way without running, and a retry is not offered.

The turn limit includes one turn for each file in the review. After an approval, an incremental review counts the files changed since that approval.
