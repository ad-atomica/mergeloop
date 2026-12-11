---
title: Reruns survive a GitHub hiccup, and branches named with a # are handled right
kind: fixed
pr: 8
---

A request to run failed jobs again that GitHub drops on the way is tried again, instead of ending reruns for that commit, and a PR whose branch name holds a `#` is no longer read, moved or deleted as the branch before the `#`. The API and agent tools see a repo you just installed MergeLoop on at once, and a batch size you lower while the queue narrows down a failed batch takes effect right away.
