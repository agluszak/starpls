# Starpls follow-up work

- Evaluate `rules_rs` after establishing the Bazel 9.4.0 baseline with `rules_rust`. Compare clean and incremental build times, dependency locking, generated protobufs, editor support and release builds on all five platforms.
- Migrate the pinned `salsa-2022` fork to current Salsa. Its cancellation fix and the old jar, snapshot and query APIs need a coordinated change across `starpls_common`, `starpls_hir` and `starpls_ide`. Exercise cancellation and concurrent edits before switching.
- Make the bundled Bazel API data reproducible. The checked-in `builtin.pb` and JSON supplements can diverge from the selected Bazel version. Generate them from pinned Bazel sources and compare completion and type information against a live server.
- Move repository lookups off interactive requests. Concurrent misses can run redundant Bazel commands, and an in-flight lookup can repopulate the cache after a module edit. Test module edits, local overrides and load resolution in already-open files.
