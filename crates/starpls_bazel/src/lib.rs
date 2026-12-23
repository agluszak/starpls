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
