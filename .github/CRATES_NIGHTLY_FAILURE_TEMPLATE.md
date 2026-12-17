---
title: "bug: nightly crate tests workflow failed"
labels: P-normal, T-bug
---

The nightly crate tests workflow has failed. This indicates external API rate limiting, RPC reliability issues, or other intermittent failures that may affect users.

Check the [nightly tests workflow page]({{ env.WORKFLOW_URL }}) for details.

This issue was raised by the workflow at `.github/workflows/test-nightly-crates.yml`.
