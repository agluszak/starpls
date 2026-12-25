# Starpls engineering notes

## Bazel IDE roadmap

Keep semantic features in Starpls and expose them through standard LSP requests. Let Zed handle file notifications, editing and presentation. Use Bazel for authoritative graph data and preserve editor results for unsaved buffers. Keep Linux amd64 as the first verification platform.

### 1. Incremental analysis and responsiveness

- [x] Measure cold and warm startup, memory, completion and edit-to-diagnostics latency on a large checkout. Record scan, search and cancellation costs separately.
- [x] Reuse Salsa's parse and line index for editor summaries. Share declarations and locations with workspace search.
- [x] Evaluate tracking the summaries themselves in Salsa and reusing semantic queries for closed files. Measure before adding persistent storage or an FST.
- [x] Scope ordinary BUILD saves to one package and preserve other packages. The live test uses an invalid neighboring package and checks both generated label removal and retention.
- [x] Exercise simultaneous saves, package creation and deletion, unsaved edits during a query and failures in the edited package. Check mixed save and watch events for unnecessary retries.
- [x] Batch affected packages in one Bazel query using the transitive local loads collected for rename. The workspace test changes a macro used directly and via a re-export while another package fails to load. A failed full query retries the known packages.
- [x] Check the load scope against Bazel rbuildfiles for repository aliases, implicit loads and unsaved changes to loads. A file with no known callers falls back to a workspace query. Avoid duplicate scans on clients without watchers.
- [x] Limit export rename to definitions and direct loaders. Tests cover unreadable unrelated files, alias preservation and shadowed names.
- [x] Narrow label rename and reference candidates by scope, then verify matches semantically. Preserve aliases and reject ambiguous edits.
- [x] Defer target documentation with completionItem/resolve when advertised by the client. Keep prior generated labels when a query fails.
- [x] Cancel obsolete work and bound background Bazel requests. Measure the cost of resolving flag documentation.

Follow rust-analyzer's [search](https://github.com/rust-lang/rust-analyzer/blob/master/crates/ide-db/src/search.rs) and [symbol index](https://github.com/rust-lang/rust-analyzer/blob/master/crates/ide-db/src/symbol_index.rs) designs. Prefer [Bazel queries](https://bazel.build/query/language) over reconstructing the dependency graph.

### 2. Bazel intelligence and workspace search

- [x] Search literal BUILD targets and top-level Starlark definitions with workspace/symbol. Check closed files, unsaved edits, exclusions and UTF-16 locations.
- [x] Add generated target locations, distinguish rules, macros, providers and extensions, and search named rc configurations.
- [x] Show target labels, call names, source locations, explicit visibility and literal deprecation messages in completion and hover. Query Bazel for the kind and location of generated targets.
- [x] Add rule docs, effective visibility and macro provenance. Rank local and attribute-compatible labels first. Include external repositories and select conditions.
- [x] Diagnose repeated literal target names on resolved rules and symbolic macros. Check a helper with the same name argument and two real rules in the CLI integration test.
- [x] Diagnose explicit `Deprecated:` documentation on resolved rules, attributes, symbolic macros, functions and keyword parameters. Check aliases, missing modules and indented examples in the workspace integration test.

### 3. Quick fixes and refactoring

- [x] Offer documented replacements for deprecated keyword arguments and directly named callables already in scope. Check resolved imports, aliases, required arguments, duplicate keywords and incompatible types.
- [x] Support replacements requiring load edits, positional or unpacked arguments and cross-module migrations. Add missing dependencies, create targets and correct labels and attributes.
- [x] Diagnose unused loads and recheck usage before removing a binding. Merge and sort adjacent, uncommented single-line loads via `source.organizeImports`. Check shadowing, stale diagnostics, comments and conflicting aliases.
- [x] Merge and sort multiline loads with attached comments. Check CRLF preservation, idempotence and ambiguous comment boundaries.
- [x] Include implicit name and visibility attributes in symbolic macro completion, signatures and argument validation.
- [x] Convert label spelling and extract variables.
- [x] Move self-contained native filegroups and aliases between packages and handle workspace/willRenameFiles. Check shadowing, ambiguity and multi-file edits before offering changes.

### 4. Bzlmod and bazelrc

- [x] Complete modules and versions from the lockfile, workspace file registries and explicitly trusted HTTPS metadata for direct dependencies, cache metadata for offline use, show docs and yanked versions and offer upgrade edits.
- [x] Explain requested vs resolved versions and transitive dependencies. Complete extensions and generated repos. Resolve includes, local overrides and apparent or canonical labels using the current Bazel mapping. Respect nested module boundaries.
- [x] Parse quotes, escapes, continuations and comments in rc files. Validate commands and flags against the selected Bazel version, complete values and build settings and diagnose deprecations.
- [x] Navigate imports and named configurations, support references and rename, report cycles and preview effective configurations.

### 5. Type system

- [x] Infer providers and fields, symbolic macro attributes, select branches, depset elements, dictionary keys and cross-module returns.
- [x] Improve narrowing through type checks, truthiness, boolean expressions and fail. Infer aspect, transition and toolchain contexts.
- [ ] Infer types across loop back edges. A first version overflowed the stack on common loops. With that repaired, it reported `Never` in working rules_rust code, so Starpls keeps upstream's behavior. Before trying again, compare diagnostics over the `.bzl` files of rules_rust, rules_python and rules_go.
- [x] Use docstrings for signatures and compare explicit API type annotations and literal defaults against Bazel 9.4.0 sources.

### 6. Editor integration

- [x] Provide inferred type and positional parameter hints, semantic tokens, and document links for labels, loads, modules and rc imports. Check navigation and highlighting in Zed.
- [x] Improve outline grouping and symbol presentation in the extension.
- [x] Connect Rust files with their targets, imports with providing labels and `crate.spec`, and generated files with their generator. Keep Rust hovers independent of Bazel's state, since Zed waits for every server before showing one.
- [ ] Reach generated modules outside the crate root's directory from Rust. Go to Definition finds nothing for the generated modules of `starpls_bazel`, declared as `#[path = "../blaze_query.rs"]`. The likely cause is that rules_rust 0.76.2 reports only `src` in `include_dirs`. Try generating these files under `src`.
- [ ] Start Rust discovery on every launch. In 3 of 16 launches on this checkout, Zed opened the file before sending `discoverConfig`, and rust-analyzer waited until the file was reopened.

Build/run tasks, build-event diagnostics and snippets are outside this roadmap.

## Editor acceptance checks on Linux amd64

- Run `tools/test-ide` after `bazelisk test -c opt //...`. Set `BUILDIFIER` to an executable path to include formatting. The fixture checks hints, tokens, links, literal extraction, file moves and migration edits with positional and literal unpacked arguments. It applies the target move and builds the caller in the modified workspace.
- The same test checks named rc configurations across an import, cycle diagnostics, unrelated rc files, yanked versions, upgrade selection, includes and inferred types. `tools/test-workspace` also checks extension and generated repository completion, overrides and repository mapping changes.
- Run `tools/test-navigation` for labels, Rust imports and generated files. It uses stub Rust rules and holds the repository mapping to check that Rust hovers don't wait for Bazel. It also checks loads inside other repositories.
- Don't pass `--lockfile_mode=off` to `bazel mod graph`. It re-evaluates module extensions, which took 25 seconds instead of 0.1 with crate_universe and held Bazel's lock.
- Run `tools/test-busy` to start Starpls while a real build holds Bazel's lock, with and without data from an earlier session.
- Ask version-only questions, such as `help flags-as-proto`, through the private output base. With `--ignore_all_rc_files`, the workspace's own server restarts if an rc file sets startup options.
- In this checkout, an HTTPS metadata check with the public Bazel Central Registry returned 56 versions for rules_rust. The hover reported 0.76.2 as requested and resolved, with its dependency list. A separate cache test removes a file registry before reading the metadata again.
- `tools/check-builtins /path/to/bazel-9.4.0` checks the pinned source annotations. The audit corrected `repository_rule.local`, `module.compatibility_level` and nullable `bazel_dep.repo_name`.
- A separate Zed 1.33.0 profile showed highlighted Starlark and followed a load to its definition. The extension repository contains the Linux editor regression test.

## Workspace indexing and responsiveness

### Live checks

Run `tools/test-workspace` and `tools/test-index` after `bazelisk build -c opt //crates/starpls`. Both talk to the server over LSP in temporary workspaces. The latter records each Bazel query and uses barriers to hold commands open during edits.

- Bazel 9.4.0 reports both BUILD files for `rbuildfiles(defs.bzl)`, including the loader using the main module's apparent name. Even when that loader has an unsaved deletion, saving the shared macro issues one query for those two packages. A prelude dependency affects unrelated packages too, so Starpls refreshes the full workspace. An unknown caller also falls back to a full query.
- Paired save and watcher notifications for two BUILD files result in one combined query. A failing package retains generated results. A newer save supersedes a blocked query. A successful query cannot restore a literal replaced by an unsaved edit. Creating and deleting a package adds and removes its generated symbols.
- Search resolves generated names to macro calls, distinguishes Starlark declaration kinds and includes edited rc configurations. Completion and hover checks cover imported rule docs, effective visibility, macro provenance, external packages, select conditions and attribute ranking.
- The index selects possible references by normalized label and package. Starpls rechecks current text against the loaded bindings and Bazel rule schema. Tests cover bare and relative labels, an apparent repository prefix, non-label strings, ambiguous macros, aliases and unrelated unreadable files.
- A blocked flag catalog leaves workspace search responsive. Five cancelled LSP requests receive cancellation responses. One worker loads flag data, one handles repository mappings and reads those of all fetched modules in one command, and target refreshes coalesce into one active query. Bazel commands have a 60-second timeout.

### Measurements

Run `tools/benchmark-workspace /path/to/bazel [server-binary]` on Linux amd64. These observations compare `63553f1` with the optimized server before the final standalone select-key reference change. The harness copied 666 tracked Bazel and Starlark files from Bazel `12a66f2e059d` into an isolated workspace with a minimal module and a 100-target probe. It measures editor indexing, not successful evaluation of Bazel's own full build graph. Both runs launch a fresh Starpls process. Cold starts use a fresh Bazel output base and warm starts reuse it.

| Metric | Baseline cold | Updated cold | Baseline warm | Updated warm |
| --- | ---: | ---: | ---: | ---: |
| Launch to first indexed symbol, ms | 7258 | 8238 | 201 | 395 |
| Server RSS, MiB | 17.8 | 24.9 | 17.5 | 26.1 |
| Search median, ms | 0.99 | 0.49 | 0.44 | 1.43 |
| Completion median, ms | 0.29 | 0.27 | 0.26 | 0.32 |
| Edit to diagnostics median, ms | 253.5 | 129.3 | 254.1 | 133.3 |
| First flag catalog, ms | 111 | 628 | 72 | 196 |
| Cached flag completion median, ms | 0.17 | 0.22 | 0.17 | 0.40 |
| Flag documentation resolve median, ms | inline | 0.15 | inline | 0.07 |

Search and completion use 20 requests each, diagnostics use 10 edits. RSS is sampled after the requests and excludes Bazel. The default analysis debounce dropped from 250 to 125 ms. Other builds and memory pressure affected these single runs, especially the updated warm run. Repeat under controlled load before attributing startup or catalog regressions to a specific change.

For a separate scanner benchmark run `bazelisk test -c opt //crates/starpls:starpls_test --test_arg=--ignored --test_arg=benchmark_scan --test_arg=--nocapture --test_output=all`. Three runs with 5,000 BUILD files and 50,000 targets took 162–170 ms for a full scan and 23–24 ms to revalidate and reuse all 5,000 summaries. In-memory search took 0.20–0.22 ms for a capped exact match, 3.02–3.09 ms for a subsequence and 2.84–2.94 ms for a miss. Fifteen cancellations after 50 ms took 154–371 µs from signal to worker return. A final run after expanding standalone select-key references, with the host under heavier load, took 291 ms for a full scan and 36 ms for a cached scan. Cancellation took 223–645 µs. The scanner checks between entries, so one large file or a slow filesystem can delay cancellation.

### Index design

Open files share Salsa's parse and UTF-16 line index. External BUILD declarations use an on-demand tracked query against the same file input as navigation. Local summaries also depend on package boundaries, exclusions, open buffers and saved load edges. Tracking every closed workspace file would require synchronizing these inputs and retaining source text even for files that never receive a semantic request. Keep compact immutable summaries, revalidate modification time, length and package on fallback scans, and parse only selected files for references and rename. The measured scan and search costs do not yet justify a persistent cache or an FST.

## Remaining limitations

- External label suggestions read literal declarations from locally available repositories. Generated target search uses the main workspace query. Rule ranking is a heuristic and visibility is displayed without checking access for the current caller.
- Profile startup, first flag catalog cost and the additional 7–9 MiB of RSS on an idle host. On Unix, fallback scans now include inode and change time. Other platforms still compare modification time, size and package.
- Rename fails conservatively for ambiguous macros and unknown rule attributes. Computed target names and indirect references through variables require deeper analysis.
- The index reads literal lists in REPO.bazel. Evaluating computed ignore patterns and refreshing closed files in clients without save or watch notifications remain open.
- The API checker compares annotated keyword names, explicit primitive types and literal defaults. Full default-value and type equivalence, arbitrary forwarded keyword arguments, and exhaustive live coverage of common attributes remain open.

- Opening a nested module as an independent workspace is still needed for a separate Bazel graph. Generated repository names require a usable graph, a lockfile entry or a literal local repository rule invocation. Dynamic macros and arbitrary computed repository names remain outside the static fallback.
- The configuration preview covers indexed workspace rc files. Escaped configuration names, user rc files and command-line overrides can make the effective command differ.
- Target moves reject computed arguments and package-relative inputs. Check the destination’s access to dependencies before accepting the change.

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
