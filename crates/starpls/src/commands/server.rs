use clap::Args;
use log::info;
use lsp_server::Connection;
use lsp_types::CompletionOptions;
use lsp_types::DeclarationCapability;
use lsp_types::HoverProviderCapability;
use lsp_types::OneOf;
use lsp_types::ServerCapabilities;
use lsp_types::SignatureHelpOptions;
use lsp_types::TextDocumentSyncCapability;
use lsp_types::TextDocumentSyncKind;

use crate::event_loop;
use crate::get_version;
use crate::make_trigger_characters;

const DEFAULT_DEBOUNCE_MS: u64 = 125;
const COMPLETION_TRIGGER_CHARACTERS: &[char] = &['.', '"', '\'', '/', ':', '@', '-'];
const SIGNATURE_HELP_TRIGGER_CHARACTERS: &[char] = &['(', ',', ')'];

#[derive(Args)]
pub(crate) struct ServerCommand {
    /// Trusted HTTPS registry for direct dependency metadata (requires curl).
    #[clap(long = "registry_url")]
    pub(crate) registry_url: Option<String>,
    /// Enable formatting with the specified Buildifier executable.
    #[clap(long = "buildifier_path")]
    pub(crate) buildifier_path: Option<String>,
    /// Path to the Bazel binary.
    #[clap(long = "bazel_path")]
    pub(crate) bazel_path: Option<String>,

    /// After receiving an edit event, the amount of time in milliseconds
    /// the server will wait for additional events before running analysis
    #[clap(long = "analysis_debounce_interval", default_value_t = DEFAULT_DEBOUNCE_MS)]
    pub(crate) analysis_debounce_interval: u64,
}

impl Default for ServerCommand {
    fn default() -> Self {
        Self {
            bazel_path: None,
            buildifier_path: None,
            registry_url: None,
            analysis_debounce_interval: DEFAULT_DEBOUNCE_MS,
        }
    }
}

impl ServerCommand {
    pub(crate) fn run(self) -> anyhow::Result<()> {
        info!("starpls, v{}", get_version());

        // Create the transport over stdio.
        let (connection, io_threads) = Connection::stdio();

        // Advertise incremental text synchronization and the supported requests.
        let mut server_capabilities = serde_json::to_value(ServerCapabilities {
            completion_provider: Some(CompletionOptions {
                resolve_provider: Some(true),
                trigger_characters: Some(make_trigger_characters(COMPLETION_TRIGGER_CHARACTERS)),
                ..Default::default()
            }),
            code_action_provider: Some(lsp_types::CodeActionProviderCapability::Options(
                lsp_types::CodeActionOptions {
                    code_action_kinds: Some(vec![
                        lsp_types::CodeActionKind::QUICKFIX,
                        lsp_types::CodeActionKind::REFACTOR_EXTRACT,
                        lsp_types::CodeActionKind::REFACTOR_REWRITE,
                        lsp_types::CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                    ]),
                    ..Default::default()
                },
            )),
            rename_provider: Some(OneOf::Left(true)),
            declaration_provider: Some(DeclarationCapability::Simple(true)),
            definition_provider: Some(OneOf::Left(true)),
            workspace_symbol_provider: Some(OneOf::Left(true)),
            document_symbol_provider: Some(OneOf::Left(true)),
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            references_provider: Some(OneOf::Left(true)),
            signature_help_provider: Some(SignatureHelpOptions {
                trigger_characters: Some(make_trigger_characters(
                    SIGNATURE_HELP_TRIGGER_CHARACTERS,
                )),
                ..Default::default()
            }),
            text_document_sync: Some(TextDocumentSyncCapability::Options(
                lsp_types::TextDocumentSyncOptions {
                    open_close: Some(true),
                    change: Some(TextDocumentSyncKind::INCREMENTAL),
                    save: Some(lsp_types::TextDocumentSyncSaveOptions::Supported(true)),
                    ..Default::default()
                },
            )),
            ..Default::default()
        })?;
        server_capabilities["workspace"] = serde_json::json!({"fileOperations":{"willRename":{"filters":[{"scheme":"file","pattern":{"glob":"**/*.bzl","matches":"file"}}]}}});
        server_capabilities["documentFormattingProvider"] = self.buildifier_path.is_some().into();
        server_capabilities["inlayHintProvider"] = true.into();
        server_capabilities["semanticTokensProvider"] = serde_json::json!({"legend":{"tokenTypes":crate::editor::TYPES,"tokenModifiers":[]},"full":true});
        server_capabilities["documentLinkProvider"] = serde_json::json!({});
        let initialize_params =
            serde_json::from_value(connection.initialize(server_capabilities)?)?;
        event_loop::process_connection(connection, self, initialize_params)?;

        // Graceful shutdown.
        info!("connection closed, exiting");
        io_threads.join()?;

        Ok(())
    }
}
