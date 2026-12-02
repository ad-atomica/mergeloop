---
title: Checks your CI runs only on queued PRs run on stacks and fixes
kind: fixed
---

A stack queued by the label on one of its PRs now gets the label on every PR in it, so a check your CI runs only on a labeled PR runs on each layer instead of never reporting. Taking the label off any layer takes the stack out of the queue.

A PR ejected for failed checks is queued again once CI on its new head finishes with no required check failed. A required check your CI runs only on a labeled PR no longer has to pass first, so the fix you push is queued again without adding the label by hand.
