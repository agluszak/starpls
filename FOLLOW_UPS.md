# Starpls engineering notes

## Linux x86-64 build comparison

On 2026-12-24 both trials built the optimized server, passed all seven Bazel test targets and produced byte-identical Rust bindings for all three protobuf schemas. Both used Bazel 9.4.0, Rust 1.100.1, the same Starpls sources and the same 176 resolved crate versions.

| Local Bazel elapsed time | rules_rust 0.76.2 | rules_rs 0.2.7 |
| --- | ---: | ---: |
| Fresh output base | 78.68 s | 161.14 s |
| No changes | 0.27 s | 1.04 s |
| Comment edit in main.rs | 4.99 s | 5.66 s |

These are single observations. Downloads, shared caches, overlapping work and different LLVM toolchains affect the timings. The rules_rs trial used its patched rules_rust, generated temporary Cargo manifests for dependency resolution and switched to the llvm module. The original LLVM toolchain failed analysis because its rules_cc selection referenced a missing use_libtool_on_macos_setting target.

Keep rules_rust for now. It resolves crate specs directly from MODULE.bazel and records the graph in MODULE.bazel.lock. The tested rules_rs setup needs Cargo.toml and Cargo.lock. Both expose the rules_rust rust-analyzer setup target. End-to-end Rust editor integration and release comparisons on other platforms remain unverified.

## Workspace indexing

The optimized scan of 5,000 local BUILD files with 50,000 literal targets took 134 ms. Five cancellations after 50 ms took 97–123 microseconds from signal to worker return. The scanner checks cancellation between directory entries. A single large file or a slow filesystem can increase latency.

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
