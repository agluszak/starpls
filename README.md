# Starpls
`starpls` is a language server for [Starlark](https://github.com/bazelbuild/starlark), the configuration language used by Bazel and Buck2.

## Installation

For Bazel projects, use Bazel 9 or newer with a `MODULE.bazel` file. Starpls
looks for `bazel` on PATH and falls back to `bazelisk`. To select an executable
explicitly, use `starpls server --bazel_path /path/to/bazel`.

### Zed

Install [agluszak/zed-starlark](https://github.com/agluszak/zed-starlark) as a
development extension in Zed.

### Other editors

Download the binary for your platform from [this fork's releases](https://github.com/agluszak/starpls/releases).
Rename it to `starpls` (or `starpls.exe` on Windows), make it executable on Unix
with `chmod +x starpls`, and put it on PATH. Configure your editor to launch
`starpls server` over standard input and output.

## Tips and Tricks

Make sure to use [PEP 484 type comments](https://peps.python.org/pep-0484/#type-comments) to document your function signatures. This helps a ton with autocomplete for situations like `rule` implementation functions. For example, if you add a type comment as in the following...

```python
def _impl(ctx):
    # type: (ctx) -> Unknown
    ctx.
    #  ^ and this period was just typed...
```

then you'll get autocomplete suggestions for the attributes on `ctx`, like `ctx.actions`, `ctx.attr`, and so on!

## Experimental features

Starpls has a number of experimental features that can be enabled via command-line arguments:

### `--experimental_infer_ctx_attributes`

Infer attributes on a rule implementation function's `ctx` parameter.

```python
def _foo_impl(ctx):
    ctx.attr.bar # type: int

foo = rule(
    implementation = _foo_impl,
    attrs = {
        "bar": attr.int(),
    },
)
```

### `--experimental_use_code_flow_analysis`

Use code flow analysis to determine additional information about types.

```python
if cond:
    x = 1
else:
    x = "abc"

x # type: int | string
```

### `--experimental_enable_label_completions`

Enables completions for labels within Bazel files. For example, given the following `BUILD.bazel` file at the repository root:

```python
my_rule(
    name = "foo"
)

my_rule(
    name = "bar",
    srcs = ["//:"],
              # ^ ... If the cursor is here, "foo" will be suggested.
)
```

## Roadmap

- Parsing
    - [x] Error resilient Starlark parser
    - [x] Syntax error reporting
- Semantic highlighting
    - [x] Unbound variables
    - [x] Type mismatches
    - [x] Function call argument validation
- Auto-completion
    - [x] Variables/function parameters
    - [x] Builtin type fields
    - [x] Rule attributes
    - [x] Custom provider fields
    - [x] Custom struct fields
- Hover
    - [x] Variable types
    - [x] Function signatures
    - [x] Function/method docs
- Go to definition
    - [x] Variables (including `load`ed symbols)
    - [x] Function definitions
    - [x] Struct fields
    - [x] Provider fields
    - [x] Labels and targets
    - [ ] Rule attributes
- Document symbols
    - [x] Variables, functions
    - [x] Bazel targets
- Type inference
    - [x] Basic type inference
    - [ ] Dataflow analysis
    - [x] PEP-484 type comments
        - [x] Variables
        - [x] Parameters (only basic types currently supported)
        - [x] Other constructs where type comments are supported
- Third-party integrations
    - [x] Bazel builtins (partial, Bazel builtins are supported but still need to handle a number of edge cases)
    - Special handling for various Bazel constructs
        - [x] `struct`s (autocomplete fields)
        - [x] providers (autocomplete and validate fields)
        - [x] rules defined with `rule` and `repository_rule` (autocomplete and validate attributes)
- Projects
    - [x] Type inference across multiple files
    - [x] `load` support
        - [x] Relative paths
        - [x] Bazel workspace
    - [x] Bazel external repositories
    - [ ] Nested local repositories

## Development

[Bazelisk](https://github.com/bazelbuild/bazelisk) reads the Bazel pin from
`.bazelversion`. Bazel fetches Rust and the dependencies declared in
`MODULE.bazel`. The protobuf generator is built from Rust sources. Linux builds
use a pinned LLVM toolchain targeting glibc 2.28. macOS and Windows builds use
the platform linker and SDK.

```sh
bazelisk test //...
bazelisk build -c opt //crates/starpls
bazel-bin/crates/starpls/starpls version
bazel-bin/crates/starpls/starpls check MODULE.bazel
```

Run `bazelisk run //xtask -- update-parser-test-data` to refresh parser fixtures.
After changing a crate version, run `bazelisk test //...` and commit the updated
`MODULE.bazel.lock` with `MODULE.bazel`. The lock contains the transitive crate
resolution. No separate Cargo workspace is required.

Release tags must match the binary target's version in
`crates/starpls/BUILD.bazel` with a leading `v`. The release workflow tests the
server and verifies its version on each supported platform before publishing.

## Known Issues

- Type guards are not supported.
- Type checker shows some false positives, especially when the definitions from the builtins proto are incorrect.
    - Because of these two issues, some type checking diagnostics are currently set to display as warnings.
- Type checking + goto definition for symbols loaded from external dependencies will only work if those dependencies have already been fetched. If you see `Could not resolve module` warnings in `load` statements, make sure to run `bazel fetch //...` to make sure the external output base is up-to-date.
- The first request for a repository mapping runs `bazel mod dump_repo_mapping`. Saving a module file clears the mapping cache.

See [follow-up work](FOLLOW_UPS.md) for larger changes.

## Acknowledgements

- `starpls` is heavily based on the [rust-analyzer](https://github.com/rust-lang/rust-analyzer/tree/master) codebase; one might consider it a vastly simplified version of rust-analyzer that works on Starlark files! As such, major thanks to the rust-analyzer team, especially [Aleksey Kladov](https://matklad.github.io/), whose [Explaining rust-analyzer](https://www.youtube.com/playlist?list=PLhb66M_x9UmrqXhQuIpWC5VgTdrGxMx3y) series on YouTube proved invaluable as a learning resource!
- `starpls`'s mechanism for carrying out type inference is heavily derived from that of [Pyright](https://github.com/microsoft/pyright).
