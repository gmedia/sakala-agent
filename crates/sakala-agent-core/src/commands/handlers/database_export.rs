//! `ExportDatabase`. The payload carries a presigned upload URL, so no error
//! built here may quote the payload.

use sakala_agent_protocol::AgentCommand;
use tokio_util::sync::CancellationToken;

use crate::ports::{CommandOutput, DatabaseExporter, RuntimeExecutionError};

pub async fn handle(
    command: &AgentCommand,
    exporter: Option<&dyn DatabaseExporter>,
    cancellation: CancellationToken,
) -> Result<CommandOutput, RuntimeExecutionError> {
    let Some(exporter) = exporter else {
        return Err(RuntimeExecutionError::unsupported_command(
            "ExportDatabase needs a node with SAKALA_DATABASE_EXPORTS_ENABLED=true",
        ));
    };
    let payload = command.export_database_payload().map_err(|error| {
        RuntimeExecutionError::new(error.code(), format!("ExportDatabase {error}"))
    })?;
    let result = exporter.export(&payload, cancellation).await?;
    serde_json::to_value(result)
        .map(CommandOutput::with_result)
        .map_err(|error| {
            RuntimeExecutionError::new(
                "runtime_execution_failed",
                format!("export result could not be serialized: {error}"),
            )
        })
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use sakala_agent_protocol::{
        CommandPoll, ExportDatabasePayload, ExportDatabaseResult, export_error_codes,
    };
    use serde_json::{Value, json};

    use super::*;

    struct FixtureExporter;

    #[async_trait]
    impl DatabaseExporter for FixtureExporter {
        async fn export(
            &self,
            payload: &ExportDatabasePayload,
            _cancellation: CancellationToken,
        ) -> Result<ExportDatabaseResult, RuntimeExecutionError> {
            assert_eq!(payload.limits.database_bytes, 1_073_741_824);
            assert_eq!(payload.limits.file_bytes, 536_870_912);
            assert_eq!(payload.limits.timeout_seconds, 600);
            Ok(ExportDatabaseResult {
                database: payload.database.clone(),
                object_key: payload.upload_url.key().clone(),
                size_bytes: 184_123_456,
                sha256: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
                    .to_owned(),
            })
        }

        async fn unavailable_reason(&self) -> Option<String> {
            None
        }

        async fn sweep(&self) {}
    }

    fn fixture() -> AgentCommand {
        serde_json::from_str::<CommandPoll>(include_str!(
            "../../../../../examples/commands/export-database.json"
        ))
        .expect("fixture")
        .data
        .remove(0)
    }

    #[tokio::test]
    async fn the_shared_command_gives_the_shared_result() {
        let output = handle(&fixture(), Some(&FixtureExporter), CancellationToken::new())
            .await
            .expect("export");
        let expected: Value = serde_json::from_str(include_str!(
            "../../../../../examples/results/export-database.json"
        ))
        .expect("fixture");
        assert_eq!(output.result, expected["result"]);
        assert!(!output.result.to_string().contains("X-Amz"));
    }

    #[tokio::test]
    async fn a_refused_payload_never_quotes_the_url() {
        let mut command = fixture();
        command.payload["upload_url"] =
            json!("https://s3.example.test/other/x.dump?X-Amz-Signature=5ecre7");
        let error = handle(&command, Some(&FixtureExporter), CancellationToken::new())
            .await
            .expect_err("refused");
        assert_eq!(error.code(), export_error_codes::UPLOAD_URL_INVALID);
        assert!(!error.to_string().contains("5ecre7"));

        let error = handle(&fixture(), None, CancellationToken::new())
            .await
            .expect_err("no exporter");
        assert_eq!(error.code(), "unsupported_runtime_command");
    }
}
