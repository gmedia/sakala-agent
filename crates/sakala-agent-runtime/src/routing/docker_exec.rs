use std::sync::Arc;

use async_trait::async_trait;

use tracing::{debug, warn};

use crate::{
    CommandSpec, NullOutputSink, ProcessRunner, RuntimeError, RuntimeReporter,
    routing::CaddyReloader,
};

/// Caddy output kept for the operator when validation or reload fails.
const OPERATOR_OUTPUT_LINES: usize = 20;
/// The `caddy` subcommands the reloader runs.
const VALIDATE: &str = "validate";
const RELOAD: &str = "reload";
/// Checks a route that serves files from inside the router: the folder is
/// there, and `/health` of the route answers on the router's own port. `$1`
/// is the folder, `$2` the host, `$3` the URL, `$4` the seconds `wget` may
/// take; values never become part of the script.
const FILES_ROUTE_CHECK_SCRIPT: &str =
    "test -d \"$1\" || exit 3; wget -q -O /dev/null -T \"$4\" --header \"Host: $2\" \"$3\"";
/// What the check asks for: the `/health` every route that serves files
/// answers itself, on the router's port, from the router.
const FILES_ROUTE_HEALTH_PATH: &str = "/health";
const FILES_ROUTE_CHECK_SECONDS: u64 = 5;
/// The check's exit code when the router does not see the folder.
const FILES_ROUTE_FOLDER_MISSING: i32 = 3;

pub struct DockerExecCaddyReloader {
    runner: Arc<dyn ProcessRunner>,
    container: String,
}

impl DockerExecCaddyReloader {
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>, container: String) -> Self {
        Self { runner, container }
    }

    fn command(&self, action: &str) -> CommandSpec {
        CommandSpec::new("docker")
            .arg("exec")
            .arg(&self.container)
            .arg("caddy")
            .arg(action)
            .arg("--config")
            .arg("/etc/caddy/Caddyfile")
            .arg("--adapter")
            .arg("caddyfile")
    }

    /// Runs each `caddy` subcommand in turn and stops at the first refusal.
    async fn run_actions(&self, actions: &[&str]) -> Result<(), RuntimeError> {
        for &action in actions {
            let output = self
                .runner
                .run(&self.command(action), &NullOutputSink)
                .await?;
            if !output.success {
                let lines = output
                    .stdout
                    .lines()
                    .chain(output.stderr.lines())
                    .collect::<Vec<_>>();
                let tail = lines[lines.len().saturating_sub(OPERATOR_OUTPUT_LINES)..].join("\n");
                warn!(
                    container = %self.container,
                    action,
                    status = %crate::error::describe_exit(output.code),
                    output = %tail,
                    "Caddy refused the route configuration"
                );
                return Err(RuntimeError::Routing(format!(
                    "the router could not {action} the route configuration ({})",
                    crate::error::describe_exit(output.code)
                )));
            }
            debug!(container = %self.container, action, "Caddy accepted the route configuration");
        }
        Ok(())
    }
}

#[async_trait]
impl CaddyReloader for DockerExecCaddyReloader {
    /// Caddy's output describes the shared router: its config path, its own
    /// log lines, and warnings about every site on the node, other tenants'
    /// included. It goes to the Agent's own log, never to the deployment's.
    async fn validate_and_reload(
        &self,
        _reporter: &dyn RuntimeReporter,
    ) -> Result<(), RuntimeError> {
        self.run_actions(&[VALIDATE, RELOAD]).await
    }

    async fn reload(&self, _reporter: &dyn RuntimeReporter) -> Result<(), RuntimeError> {
        self.run_actions(&[RELOAD]).await
    }

    async fn reload_after_rollback(&self) {
        let _ = self
            .runner
            .run(&self.command(RELOAD), &NullOutputSink)
            .await;
    }

    async fn verify_files_route(&self, host: &str, root: &str) -> Result<(), RuntimeError> {
        let command = CommandSpec::new("docker")
            .arg("exec")
            .arg(&self.container)
            .arg("sh")
            .arg("-c")
            .arg(FILES_ROUTE_CHECK_SCRIPT)
            .arg("sh")
            .arg(root)
            .arg(host)
            .arg(format!(
                "http://127.0.0.1:{}{FILES_ROUTE_HEALTH_PATH}",
                crate::routing::ROUTER_PORT
            ))
            .arg(FILES_ROUTE_CHECK_SECONDS.to_string());
        let output = self.runner.run(&command, &NullOutputSink).await?;
        if output.success {
            return Ok(());
        }
        let reason = if output.code == Some(FILES_ROUTE_FOLDER_MISSING) {
            "the router does not see the site's folder; check that SAKALA_STATIC_FILES_DIR is mounted at SAKALA_STATIC_FILES_ROUTER_DIR"
        } else {
            "the route that serves the site's files did not answer"
        };
        warn!(
            container = %self.container,
            host,
            status = %crate::error::describe_exit(output.code),
            reason,
            "the router did not serve a static site"
        );
        Err(RuntimeError::Routing(reason.to_owned()))
    }
}

/// Reads Caddy's request counters from its admin endpoint inside the router
/// container, keeping only the request counter lines: the full output repeats
/// every host in several histograms and would outgrow the captured output on a
/// busy node. The address is an IP, not `localhost`, because BusyBox `wget`
/// tries `::1` first and `admin localhost:2019` listens on `127.0.0.1` only. A
/// failed read exits non-zero; a read without any counter line is empty.
const CADDY_REQUEST_COUNTERS_SCRIPT: &str = "m=$(wget -qO- http://127.0.0.1:2019/metrics) || exit 1; \
printf '%s\\n' \"$m\" | grep '^caddy_http_requests_total' || true";

/// Reads Caddy's request counters through its local admin endpoint. The agent
/// only reads them to judge idleness; it never serves or forwards them.
pub struct DockerExecCaddyMetrics {
    runner: Arc<dyn ProcessRunner>,
    container: String,
}

impl DockerExecCaddyMetrics {
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>, container: String) -> Self {
        Self { runner, container }
    }

    /// The request counter lines of the router's Prometheus text exposition, or
    /// an error that names only the exit status. The output is not logged.
    pub async fn read(&self) -> Result<String, RuntimeError> {
        let command = CommandSpec::new("docker")
            .arg("exec")
            .arg(&self.container)
            .arg("sh")
            .arg("-c")
            .arg(CADDY_REQUEST_COUNTERS_SCRIPT);
        let output = self.runner.run(&command, &NullOutputSink).await?;
        if !output.success {
            return Err(RuntimeError::Routing(format!(
                "the router's request counters could not be read ({})",
                crate::error::describe_exit(output.code)
            )));
        }
        Ok(output.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exit code the reloader reads as a missing folder is the one the
    /// script exits with, and every value reaches the script as a parameter.
    #[test]
    fn the_files_route_check_names_its_folder_exit_code_and_takes_values_as_parameters() {
        assert!(FILES_ROUTE_CHECK_SCRIPT.contains(&format!("exit {FILES_ROUTE_FOLDER_MISSING}")));
        for parameter in ["\"$1\"", "\"$3\"", "\"$4\"", "Host: $2"] {
            assert!(FILES_ROUTE_CHECK_SCRIPT.contains(parameter), "{parameter}");
        }
    }
}
