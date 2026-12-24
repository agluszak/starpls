use std::fs;
use std::path::Path;

use prost::Message;

pub use crate::builtin::Builtins;
pub use crate::label::Label;
pub use crate::label::ParseError;

pub mod attr;
pub mod build_language;
pub mod client;
pub mod env;
pub mod label;

#[path = "../blaze_query.rs"]
pub mod build;
#[path = "../builtin.rs"]
pub mod builtin;
#[path = "../bazel_flags.rs"]
pub mod flags;

pub const BUILTINS_TYPES_DENY_LIST: &[&str] = &[
    "Attribute",
    "bool",
    "bytes",
    "builtin_function_or_method",
    "dict",
    "float",
    "function",
    "int",
    "list",
    "range",
    "string",
    "struct",
    "Target",
    "tuple",
    "None",
    "NoneType",
];

pub const BUILTINS_VALUES_DENY_LIST: &[&str] = &[
    "False",
    "True",
    "None",
    "abs",
    "all",
    "any",
    "bool",
    "dict",
    "dir",
    "enumerate",
    "fail",
    "float",
    "getattr",
    "hasattr",
    "hash",
    "int",
    "len",
    "list",
    "max",
    "min",
    "print",
    "range",
    "repr",
    "reversed",
    "sorted",
    "str",
    "tuple",
    "type",
    "zip",
];

pub const KNOWN_PROVIDER_TYPES: &[&str] = &[
    "AnalysisTestResultInfo",
    "AndroidNeverLinkLibrariesProvider",
    "ApkInfo",
    "BaselineProfileProvider",
    "CcInfo",
    "CcToolchainConfigInfo",
    "CcToolchainInfo",
    "ConstraintSettingInfo",
    "ConstraintValueInfo",
    "DebugPackageInfo",
    "DefaultInfo",
    "ExecutionInfo",
    "FeatureFlagInfo",
    "FilesToRunProvider",
    "GeneratedExtensionRegistryProvider",
    "IncompatiblePlatformProvider",
    "InstrumentedFilesInfo",
    "java_compilation_info",
    "java_output_jars",
    "JavaRuntimeInfo",
    "JavaToolchainInfo",
    "ObjcProvider",
    "OutputGroupInfo",
    "PackageSpecificationInfo",
    "PlatformInfo",
    "ProguardSpecProvider",
    "ProtoRegistryProvider",
    "PyInfo",
    "PyRuntimeInfo",
    "RunEnvironmentInfo",
    "TemplateVariableInfo",
    "ToolchainInfo",
    "ToolchainTypeInfo",
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum APIContext {
    Bzl,
    Build,
    Module,
    Repo,
    Prelude,
    Cquery,
    Vendor,
}

pub fn load_builtins(path: impl AsRef<Path>) -> anyhow::Result<Builtins> {
    let data = fs::read(path)?;
    decode_builtins(&data)
}

pub fn decode_builtins(data: &[u8]) -> anyhow::Result<Builtins> {
    let builtins = Builtins::decode(data)?;
    Ok(builtins)
}

/// Convert HTML in Bazel builtin descriptions and type names to Starlark help text.
pub fn normalize_doc(text: &str, is_type: bool) -> String {
    // The main thing we need to normalize is that many Bazel types in
    // builtins file are wrapped with HTML tags, e.g. `<a>None</a>`.
    // We fix this by removing any text between angle brackets.
    let mut s = String::new();
    let mut in_tag = false;
    let chars = text.chars();
    let mut tag = String::new();

    for ch in chars {
        match (ch, in_tag) {
            ('<', _) => in_tag = true,
            ('>', _) => {
                match tag.as_str() {
                    "p" => s.push_str("\n\n"),
                    "code" | "/code" if !is_type => s.push('`'),
                    _ => {}
                }
                in_tag = false;
                tag.truncate(0);
            }
            (_, true) => tag.push(ch),
            (_, false) => s.push(ch),
        }
    }

    s.to_string()
}
