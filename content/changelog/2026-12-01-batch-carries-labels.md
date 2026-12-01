---
title: A batch's checks see the labels of the PRs in it
kind: fixed
---

The draft PR that tests a batch now carries every label its PRs have, other than the queue's own, before its checks start. A check your CI skips for a labeled PR, such as one that allows a breaking API change, no longer fails every batch that PR joins.
