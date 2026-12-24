# Starpls engineering notes

## Bazel IDE roadmap

Keep semantic features in Starpls and expose them through standard LSP requests. Let Zed handle file notifications, editing and presentation. Use Bazel for authoritative graph data and preserve editor results for unsaved buffers. Keep Linux amd64 as the first verification platform.

### 1. Incremental analysis and responsiveness

- [ ] Measure cold and warm startup, memory, completion and edit-to-diagnostics latency on a large checkout. Record scan, search and cancellation costs separately.
- [x] Reuse Salsa's parse and line index for editor summaries. Share declarations and locations with workspace search.
- [ ] Evaluate tracking the summaries themselves in Salsa and reusing semantic queries for closed files. Measure before adding persistent storage or an FST.
- [x] Scope ordinary BUILD saves to one package and preserve other packages. The live test uses an invalid neighboring package and checks both generated label removal and retention.
- [ ] Exercise simultaneous saves, package creation and deletion, unsaved edits during a query and failures in the edited package. Check mixed save and watch events for unnecessary retries.
- [x] Batch affected packages in one Bazel query using the transitive local loads collected for rename. The workspace test changes a macro used directly and via a re-export while another package fails to load. A failed full query retries the known packages.
- [ ] Check the load scope against Bazel rbuildfiles for repository aliases, implicit loads and unsaved changes to loads. A file with no known callers falls back to a workspace query. Avoid duplicate scans on clients without watchers.
- [x] Limit export rename to definitions and direct loaders. Tests cover unreadable unrelated files, alias preservation and shadowed names.
- [ ] Narrow label rename and reference candidates by scope, then verify matches semantically. Preserve aliases and reject ambiguous edits.
- [x] Defer target documentation with completionItem/resolve when advertised by the client. Keep prior generated labels when a query fails.
- [ ] Cancel obsolete work and bound background Bazel requests. Measure the cost of resolving flag documentation.

Follow rust-analyzer's [search](https://github.com/rust-lang/rust-analyzer/blob/master/crates/ide-db/src/search.rs) and [symbol index](https://github.com/rust-lang/rust-analyzer/blob/master/crates/ide-db/src/symbol_index.rs) designs. Prefer [Bazel queries](https://bazel.build/query/language) over reconstructing the dependency graph.

### 2. Bazel intelligence and workspace search

- [x] Search literal BUILD targets and top-level Starlark definitions with workspace/symbol. Check closed files, unsaved edits, exclusions and UTF-16 locations.
- [ ] Add generated target locations, distinguish rules, macros, providers and extensions, and search named rc configurations.
- [x] Show target labels, call names, source locations, explicit visibility and literal deprecation messages in completion and hover. Query Bazel for the kind and location of generated targets.
- [ ] Add rule docs, effective visibility and macro provenance. Rank local and attribute-compatible labels first. Include external repositories and select conditions.
- [x] Diagnose repeated literal target names on resolved rules and symbolic macros. Check a helper with the same name argument and two real rules in the CLI integration test.
- [x] Diagnose explicit `Deprecated:` documentation on resolved rules, attributes, symbolic macros, functions and keyword parameters. Check aliases, missing modules and indented examples in the workspace integration test.

### 3. Quick fixes and refactoring

- [x] Offer documented replacements for deprecated keyword arguments and directly named callables already in scope. Check resolved imports, aliases, required arguments, duplicate keywords and incompatible types.
- [ ] Support replacements requiring load edits, positional or unpacked arguments and cross-module migrations. Add missing dependencies, create targets and correct labels and attributes.
- [x] Diagnose unused loads and recheck usage before removing a binding. Merge and sort adjacent, uncommented single-line loads via `source.organizeImports`. Check shadowing, stale diagnostics, comments and conflicting aliases.
- [x] Merge and sort multiline loads with attached comments. Check CRLF preservation, idempotence and ambiguous comment boundaries.
- [x] Include implicit name and visibility attributes in symbolic macro completion, signatures and argument validation.
- [ ] Convert label spelling and extract variables.
- [ ] Move targets between packages and handle workspace/willRenameFiles. Check shadowing, ambiguity and multi-file edits before offering changes.

### 4. Bzlmod and bazelrc

- [ ] Complete modules and versions using configured registries, cache metadata for offline use, show docs and yanked versions and offer upgrade edits.
- [ ] Explain requested vs resolved versions and transitive dependencies. Complete extensions and generated repos. Resolve include files, overrides, nested repositories and apparent/canonical names.
- [ ] Parse quotes, escapes, continuations and comments in rc files. Validate commands and flags against the selected Bazel version, complete values and build settings and diagnose deprecations.
- [ ] Navigate imports and named configurations, support references and rename, report cycles and preview effective configurations.

### 5. Type system

- [ ] Infer providers and fields, symbolic macro attributes, select branches, depset elements, dictionary keys and cross-module returns.
- [ ] Improve narrowing through type checks, truthiness, boolean expressions, fail and loops. Infer aspect, transition and toolchain contexts.
- [ ] Use docstrings for signatures and verify generated API types and defaults against Bazel sources.

### 6. Editor integration

- [ ] Provide inferred type and positional parameter hints, semantic tokens, and document links for labels, loads, modules and rc imports. Check navigation and highlighting in Zed.
- [ ] Improve outline grouping and symbol presentation in the extension.

Build/run tasks, build-event diagnostics and snippets are outside this roadmap.

## Workspace indexing

An optimized Linux amd64 run over 5,000 synthetic BUILD files with 50,000 literal targets took 112 ms before indexing symbol locations and 133 ms afterward. Five cancellations after 50 ms took 70–101 microseconds from signal to worker return. The scanner checks cancellation between directory entries. A single large file or a slow filesystem can increase latency.

| In-memory search | Results | Time |
| --- | ---: | ---: |
| `target_8` | 256 (limit) | 0.17 ms |
| `pkg4194:t9` | 1 | 2.25 ms |
| `missing` | 0 | 1.16 ms |

These are single observations excluding LSP serialization and transport. Search walks the existing summaries, ranks exact and prefix matches before subsequences and caps the result size. Revisit this choice if real workspaces show slow searches.

With rule metadata, three subsequent runs on the same fixture took 167–219 ms to scan (median 170 ms). Search took 0.21–3.64 ms. Other builds were active during these measurements. Profile metadata allocation and repeat under controlled load before attributing the difference to a specific change.

Reproduce with `bazelisk test -c opt //crates/starpls:starpls_test --test_arg=--ignored --test_arg=benchmark_scan --test_arg=--nocapture --test_output=all`.

## Remaining limitations

- Rename fails conservatively for ambiguous macros and unknown rule attributes. Computed target names and indirect references through variables require deeper analysis.
- The index reads literal lists in REPO.bazel. Evaluating computed ignore patterns and refreshing closed files in clients without save or watch notifications remain open.
- The API checker compares annotated keyword names. Full default-value and type equivalence, arbitrary forwarded keyword arguments, and exhaustive live coverage of common attributes remain open.

## Dependency audit on 2026-12-24

Direct dependencies were current after the update. The table lists indirect dependencies with older versions in the resolved graph. Some packages have multiple versions because dependents require different releases. Check upstream version constraints before overriding them.

| Source | Dependency | Resolved | Latest stable |
| --- | --- | --- | --- |
| Bazel Central Registry | `abseil-cpp` | 20250814.1 | 20260817.0 |
| Bazel Central Registry | `apple_support` | 2.5.2 | 2.14.0 |
| Bazel Central Registry | `aspect_bazel_lib` | 2.19.3 | 2.22.5 |
| Bazel Central Registry | `bazel_features` | 1.50.0 | 1.59.0 |
| Bazel Central Registry | `bazel_lib` | 3.2.0 | 3.9.0 |
| Bazel Central Registry | `bazel_skylib` | 1.8.2 | 1.9.2 |
| Bazel Central Registry | `gawk` | 5.3.2.bcr.1 | 5.4.0.bcr.5 |
| Bazel Central Registry | `googletest` | 1.17.0 | 1.18.0.bcr.1 |
| Bazel Central Registry | `jq.bzl` | 0.1.0 | 0.8.0 |
| Bazel Central Registry | `jsoncpp` | 1.9.6 | 1.9.6.bcr.2 |
| Bazel Central Registry | `nlohmann_json` | 3.6.1 | 3.12.0.bcr.3 |
| Bazel Central Registry | `package_metadata` | 0.0.15 | 0.0.16 |
| Bazel Central Registry | `protobuf` | 33.4 | 37.1 |
| Bazel Central Registry | `pybind11_bazel` | 2.12.0 | 3.0.3 |
| Bazel Central Registry | `re2` | 2024-07-02.bcr.1 | 2025-11-05.bcr.1 |
| Bazel Central Registry | `rules_android` | 0.1.1 | 0.8.3 |
| Bazel Central Registry | `rules_apple` | 4.1.0 | 5.5.0 |
| Bazel Central Registry | `rules_cc` | 0.2.17 | 0.2.31 |
| Bazel Central Registry | `rules_java` | 9.1.0 | 10.0.0 |
| Bazel Central Registry | `rules_jvm_external` | 6.7 | 7.3 |
| Bazel Central Registry | `rules_kotlin` | 1.9.6 | 2.5.0 |
| Bazel Central Registry | `rules_pkg` | 1.0.1 | 1.4.0 |
| Bazel Central Registry | `rules_python` | 1.7.0 | 2.5.2 |
| Bazel Central Registry | `rules_shell` | 0.6.1 | 0.10.0 |
| Bazel Central Registry | `rules_swift` | 3.1.2 | 4.5.0 |
| Bazel Central Registry | `stardoc` | 0.7.2 | 0.8.1 |
| Bazel Central Registry | `swift_argument_parser` | 1.3.1.2 | 1.7.1 |
| Bazel Central Registry | `tar.bzl` | 0.6.0 | 0.10.10 |
| Bazel Central Registry | `with_cfg.bzl` | 0.12.0 | 1.1.0 |
| Bazel Central Registry | `yq.bzl` | 0.1.1 | 0.4.0 |
| Bazel Central Registry | `zlib` | 1.3.1.bcr.5 | 1.4 |
| crates.io | `allocator-api2` | 0.2.22 | 0.4.0 |
| crates.io | `bitflags` | 1.3.2, 2.13.2 | 2.13.2 |
| crates.io | `fluent-uri` | 0.1.4 | 0.4.1 |
| crates.io | `foldhash` | 0.1.5, 0.2.0 | 0.2.0 |
| crates.io | `hashbrown` | 0.14.5, 0.15.5, 0.17.2 | 0.17.2 |
| crates.io | `itertools` | 0.15.0, 0.16.0 | 0.16.0 |
| crates.io | `lock_api` | 0.4.14, 0.5.0 | 0.5.0 |
| crates.io | `parking_lot_core` | 0.10.0, 0.9.12 | 0.10.0 |
| crates.io | `redox_syscall` | 0.5.18, 0.9.5 | 0.10.0 |
| crates.io | `rustc-hash` | 1.1.0, 2.1.5 | 2.1.5 |
| crates.io | `syn` | 2.0.119, 3.0.10 | 3.0.10 |
| crates.io | `unicode-width` | 0.1.14, 0.2.3 | 0.2.3 |
| crates.io | `windows-link` | 0.101.0, 0.2.1 | 0.101.0 |
| crates.io | `windows-sys` | 0.101.0, 0.61.2 | 0.101.0 |
