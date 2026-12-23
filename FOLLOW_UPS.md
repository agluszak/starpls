# Starpls follow-up work

- Evaluate `rules_rs` after establishing the Bazel 9.4.0 baseline with `rules_rust`. Compare clean and incremental build times, dependency locking, generated protobufs, editor support and release builds on all five platforms.
- Audit the handwritten JSON supplements against the pinned Bazel API. Compare completions and inferred types against a live Bazel workspace on each pin update.
- Improve target rename by checking attribute types for label-shaped strings and reporting ambiguous macro-generated names.
- Test workspace indexing with glob patterns in `.bazelignore`, large monorepos and editors without dynamic file watching. Measure cancellation latency during indexing.
- Add a repeatable integration fixture for cold repository fetches, module alias edits and switching Bazel versions in a running server.
