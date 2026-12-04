---
title: A job that passes when it runs again is named as flaky
kind: improved
---

When a required GitHub Actions job fails, runs again and passes, the PR's MergeLoop comment says so as it merges: it names each job, links the log of the attempt that failed, and says whether one of its steps failed (a test failure) or none did (an infrastructure failure, as a lost runner). `pull_status` shows the same as a `rerun-passed` event.

When GitHub refuses to run the jobs again, the comment now says why: the App's request for `actions: write` waits for your account's owner to accept it, or the App does not request that permission at all.
