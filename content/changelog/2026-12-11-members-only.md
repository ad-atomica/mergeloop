---
title: Keep a self-hosted MergeLoop to your organization
kind: new
pr: 5
---

Set `MERGEPATROL_ALLOWED_ORG` to a GitHub organization, and only its members can use your MergeLoop: to sign in to the dashboard, or to call its API and MCP server. Without it, anyone with a GitHub account can sign in, as before.

An existing GitHub App needs read access to the organization's members first.

If you set `MERGEPATROL_JOB_PROXY_BIND`, the dashboard's port no longer serves what jobs use, and MergeLoop needs `MERGEPATROL_JOB_PROXY_URL` too.
