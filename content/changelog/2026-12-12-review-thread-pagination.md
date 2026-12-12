---
title: The queue waits for review threads past the first 100
kind: fixed
pr: 64
---

When the review gate checks **Require resolved comments**, it now counts open threads past the first 100. Resolving the last open thread clears that hold.
