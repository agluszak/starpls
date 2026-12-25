# Starpls
`starpls` is a language server for [Starlark](https://github.com/bazelbuild/starlark), the configuration language used by Bazel and Buck2.

## Maintainers

- [Andrzej Głuszak](https://github.com/agluszak) maintains this fork.
- [withered-magic](https://github.com/withered-magic/starpls) created upstream Starpls.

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

## Bazel editing

- Search project symbols for literal BUILD labels, top-level functions and bindings in Starlark files. Try a target name or its full label. Results include unsaved edits and are limited to 256 matches.
- Use workspace symbol search for BUILD targets, macro-generated labels, Starlark definitions and named rc configurations such as `build:ci`. Generated labels jump to the macro call.
- Type `//pkg:`, `:` or `@repo//pkg:` for label completion. Starpls prioritizes nearby packages and common attribute matches, including conditions inside `select()`. External suggestions use literal declarations in locally available BUILD files.
- Hover over a label or resolve a completion to see its declaration, rule help, visibility, macro origin and deprecation message when available. Unsaved BUILD edits take precedence over disk declarations.
- Starpls and `starpls check` flag duplicate literal names for recognized rules and symbolic macros in BUILD files.
- Complete an exported symbol from a workspace `.bzl` file to insert a `load()`, or apply the quick fix on an undefined name.
- Starpls warns about unused imports in BUILD and .bzl files. Apply the quick fix to remove one binding, or add `# @unused` on its line to keep it. Organize Imports sorts and merges adjacent loads, including multiline statements. Comments above or beside an individual binding move with it. Blank lines and comments between statements separate groups. Starpls skips groups with conflicting aliases, formatting directives or ambiguous comments.
- Calls and keyword arguments marked with an explicit `Deprecated:` section in their documentation show the migration advice at the call site. This works through aliases for resolved functions, rules and symbolic macros. For instructions such as `Deprecated: Use new_name instead.`, Starpls can rename a keyword or switch to an available callable from the same module. It checks keyword names, required arguments and inferred types. It can add a missing load, including an explicit cross-module replacement such as `Deprecated: Use //pkg:api.bzl%current instead.`. Positional arguments must retain their parameter names. Literal list, tuple and dictionary spreads are checked before offering the edit. Dynamic spreads keep the warning only.
- Rename a top-level Starlark export or a literal BUILD target across the workspace. Explicit import aliases keep their local spelling. Find References and Rename check label attributes against the live Bazel rule schema. Rename preserves repository prefixes and stops on ambiguous macros.
- Jump from `bazel_dep`, `use_extension` and `use_repo` to modules, extension definitions and generated repositories. Starpls resolves mappings and fetches missing repositories in the background. Saving a module file invalidates the mapping cache.
- Start while a build is running. Bazel runs one command at a time in a workspace, so Starpls first uses the repository mappings and native rules from its last session, then replaces them once Bazel answers. The first time you open a workspace during a build, jumps into other repositories start to work when that build ends. Rename asks you to try again while Bazel is busy.
- In `.bazelrc`, type `build:ci --jo` for command-specific completions or hover over a flag for documentation. Starpls reads `help flags-as-proto` from the selected Bazel executable and refreshes the catalog when the worktree's `.bazelversion` changes. Use Bazelisk to follow that pin.
- Go to definition follows chains of re-exports to the original symbol. If a link is missing or cyclic, navigation stops at the last resolved declaration.
- A background Bazel query supplements local completions with macro-generated targets. Saving an indexed BUILD file refreshes its package. For shared Starlark edits, Starpls follows indexed local loads and refreshes the affected packages together. Unknown callers and structural changes can trigger a full query. Concurrent edits are coalesced. Local suggestions remain available if Bazel fails.

### Reading Rust in Bazel projects

Run Starpls next to rust-analyzer on Rust files to connect them with the Bazel graph. Rust-analyzer keeps Go to Definition, completion and editing. Starpls adds to hover and answers Go to Declaration.

- On an import, hover shows the providing label, the target that depends on it, its Rust source, the resolved crate version and its `crate.spec`. Go to Declaration lists the providing target and the `crate.spec`. Renamed crates and `aliases` work too, as do crates from Cargo manifests whose labels appear in `deps`.
- Elsewhere in a Rust file, Go to Declaration opens the targets that compile it.
- In a generated file, Go to Declaration lists the generating target, its inputs, its tools and the rule definition. Hover over the first line for the same links.
- In BUILD files, hover over a label for the target's kind, visibility, crate, edition and direct dependencies, including through aliases into external repositories. Go to Declaration opens the crate root, and Go to Definition still opens the target.

Starpls reads targets as written in BUILD files. It doesn't see targets created by macros, evaluate `select()` or calls such as `all_crate_deps()`, or find the owner of a file whose `srcs` are computed. While Bazel is busy, hovers on Rust imports may omit external targets. They never wait, so rust-analyzer's hovers aren't delayed.

### Editing with the development server

- Select a literal in a top-level statement to extract a variable. Use code actions on a label to switch between relative and absolute spelling, fix an unambiguous typo or create a missing filegroup. On an unresolved external load, Starpls can suggest a direct dependency when it knows a stable version.
- To move a self-contained native `filegroup` or `alias`, rename it to `//destination:unchanged_name`. The destination needs a BUILD file. Starpls preserves access from the original package and updates direct label references. Review the diff for visibility of inputs. Moving a .bzl file in a client supporting `workspace/willRenameFiles` also adjusts loads.
- In MODULE.bazel, complete module names, versions, extension names and generated repositories. Hover over a dependency to compare requested and resolved versions. The graph comes from `bazel mod graph --output=json --extension_info=all --nofetch` when available. Cached lockfile entries and local declarations still provide suggestions with a cold or incomplete graph.
- Starpls highlights outdated `bazel_dep` and `single_version_override` versions and offers an upgrade quick fix on each literal. A separate warning flags disagreements between them. A `local_path_override` suppresses both checks, including across literal `include()` calls.
- For the `crate` extension from `@rules_rust//crate_universe:extensions.bzl`, Starpls checks exact pins such as `crate.spec(package = "anyhow", version = "=1.0.105")`. The quick fix preserves the `=`. Both registries skip prereleases and known yanked versions.
- Opening or editing a module file automatically checks versioned dependency names against the Bazel Central Registry and the crates.io sparse index using curl. A custom `--registry` in the workspace rc disables the default BCR lookup. Starpls reads local `file://` registries directly. Use `server --registry_url https://example.org` to select a trusted HTTPS Bazel registry.
- Starpls shares metadata across workspaces in `$XDG_CACHE_HOME/starpls` or `~/.cache/starpls`. Each package URL is checked at most once per 24 hours, including failed attempts. Refreshes reuse HTTP ETags when available and keep the last successful result offline.
- In rc files, follow imports and named configurations, rename a configuration, or hover to preview its options in command order. Preview follows indexed workspace imports and expands nested configurations. Machine-specific rc files and command-line overrides can change the final invocation.
- Enable inlay hints in the editor for assignment types and positional parameter names. The server also supplies semantic tokens and document links. For formatting, pass `server --buildifier_path /absolute/path/to/buildifier`. Buildifier receives the buffer on stdin and its filename via `-path`.

## Type inference

The language server and `starpls check` infer the context from a rule's implementation function. Type a period after `ctx.attr`, `ctx.files`, `ctx.file`, `ctx.executable` or `ctx.outputs` to see the relevant attributes.

```python
def _impl(ctx):
    config = ctx.file.config      # File
    inputs = ctx.files.srcs       # list[File]
    count = ctx.attr.count        # int

demo = rule(
    implementation = _impl,
    attrs = {
        "config": attr.label(allow_single_file = True, mandatory = True),
        "srcs": attr.label_list(),
        "count": attr.int(),
    },
)
```

Control-flow analysis narrows union types through comparisons with `None`, truthiness, boolean guards and `type(x)` checks. It tracks exits through `fail()`. It does not follow loop back edges. The checker infers provider fields, literal dictionary entries, `select` alternatives, depset elements, macro parameters and simple cross-module returns. Typed docstring entries such as `value (int): Count.` under `Args:` and `string: Description.` under `Returns:` supplement explicit annotations. [PEP 484 type comments](https://peps.python.org/pep-0484/#type-comments) can describe helper functions.

```python
def example(enabled):
    value = "text" if enabled else None
    if value == None:
        return
    print(value.upper())  # value is a string here
```

These features run automatically. Remove the old experimental arguments from editor launch commands when upgrading.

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
    - [x] Branch analysis and early returns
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
    - [x] Nested package roots and mapped local overrides
    - [ ] Independent module graphs for multiple nested projects in one server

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

Run `tools/test-workspace` after the optimized build to exercise cold repository
fetches, alias changes, Bazel API completions and hover types, and flag help
across two Bazel versions. This Linux CI check needs Python 3 and Bazelisk.
Run `tools/test-index` for incremental queries, symbol search, references,
rename and cancellation. Both tests use temporary workspaces. See
[FOLLOW_UPS.md](FOLLOW_UPS.md#workspace-indexing-and-responsiveness) for performance measurements.
Clients without dynamic file watching revalidate the index on save. Use literal directory prefixes in `.bazelignore`
and glob patterns in `ignore_directories(["**/generated"])` in `REPO.bazel`.

Run `tools/check-builtins /path/to/bazel-source` to compare the handwritten
keyword lists against the pinned source. This also runs during regeneration.
Run `tools/update-builtins` to regenerate the bundled API and protobuf schemas
from the pinned Bazel sources. When changing `.bazelversion`, update the source
archive checksum in the script and review the generated changes.

Run `bazelisk run //xtask -- update-parser-test-data` to refresh parser fixtures.
After changing a crate version, run `bazelisk test //...` and commit the updated
`MODULE.bazel.lock` with `MODULE.bazel`. The lock contains the transitive crate
resolution. No separate Cargo workspace is required.

Release tags must match the binary target's version in
`crates/starpls/BUILD.bazel` with a leading `v`. The release workflow tests the
server and verifies its version on each supported platform before publishing.

## Known Issues

- After or inside a loop, a variable has the combined type of its assignments that precede the use. Later assignments in the loop body aren't considered. Functions with conditional returns may still need a return annotation.
- Type checker shows some false positives, especially when the definitions from the builtins proto are incorrect.
    - Because of these two issues, some type checking diagnostics are currently set to display as warnings.
- External navigation needs a working Bazel module graph. If fetching fails, run `bazel fetch //...` in the workspace to inspect the error.
- Rename cannot infer dynamically computed names or rewrite external repositories.

See [follow-up work](FOLLOW_UPS.md) for larger changes.

## Acknowledgements

- `starpls` is heavily based on the [rust-analyzer](https://github.com/rust-lang/rust-analyzer/tree/master) codebase; one might consider it a vastly simplified version of rust-analyzer that works on Starlark files! As such, major thanks to the rust-analyzer team, especially [Aleksey Kladov](https://matklad.github.io/), whose [Explaining rust-analyzer](https://www.youtube.com/playlist?list=PLhb66M_x9UmrqXhQuIpWC5VgTdrGxMx3y) series on YouTube proved invaluable as a learning resource!
- `starpls`'s mechanism for carrying out type inference is heavily derived from that of [Pyright](https://github.com/microsoft/pyright).
