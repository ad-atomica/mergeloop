---
title: A second review no longer fails on a finding it reports again
kind: fixed
---

When the agent reviewed a PR again after its author fixed what it sent back, it could report a fixed finding without saying what kind it was, and the whole review failed with "missing field `kind`". Such a finding now counts as `other`, and the review goes on.
