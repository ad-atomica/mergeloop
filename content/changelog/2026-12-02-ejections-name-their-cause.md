---
title: Fewer wrong reasons when a PR leaves the queue
kind: fixed
---

A large PR no longer leaves the queue when GitHub times out building its rebased tree: MergeLoop builds the tree in smaller steps. When GitHub does not move a PR to the commit MergeLoop pushed, the PR leaves with that reason, not a suggestion that its checks were renamed. A queued PR whose threads were just resolved is read again once GitHub shows the change, and an ejection no longer ends its reason with two periods.
