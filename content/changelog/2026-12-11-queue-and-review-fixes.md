---
title: Failed jobs run again after a GitHub hiccup, and a just-installed repo is seen at once
kind: fixed
---

A request to run failed jobs again that GitHub drops on the way is tried again, instead of ending reruns for that commit. A repo you just installed MergeLoop on is recognized at once, not up to five minutes later. A batch size you lower while the queue is narrowing down a failed batch takes effect right away. Review threads whose titles hold runs of dashes match their findings again.
