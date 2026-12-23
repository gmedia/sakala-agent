//! `RuntimeExecutor::bridge_networks` of the Docker runtime, driven through a
//! scripted process runner that answers its three Docker calls the way Docker
//! 29 prints them.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sakala_agent_core::ports::{AddressOwner, RuntimeExecutor, RuntimeNetwork, WorkloadAddress};
use sakala_agent_runtime::{
    CommandSpec, DockerRuntimeConfig, DockerRuntimeExecutor, ProcessOutput, ProcessOutputSink,
    ProcessRunner, RuntimeError,
};
use tempfile::TempDir;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

const PROJECT: &str = "ff66ed4a-6303-4be6-8ef4-63c28b112680";
const DEPLOYMENT: &str = "4f1f21ef-730d-42d5-a46d-d965353cb993";
const AGENT: &str = "node-1";
const CREATED: &str = "2026-12-23T13:24:37.671549857Z";
const STARTED: &str = "2026-12-23T13:34:16.893589215Z";

struct ScriptedRunner {
    networks: String,
    containers: String,
    /// What the inspect calls print to stderr, with exit code 1.
    gone: Option<&'static str>,
    commands: Mutex<Vec<String>>,
}

#[async_trait]
impl ProcessRunner for ScriptedRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        _sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        let command = spec
            .args
            .iter()
            .map(|argument| argument.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let (stdout, inspects) = if command.starts_with("network ls") {
            ("n1\nn2\nn3\n".to_owned(), false)
        } else if command.starts_with("network inspect") {
            (self.networks.clone(), true)
        } else {
            (self.containers.clone(), true)
        };
        self.commands.lock().expect("commands").push(command);
        let stderr = self.gone.filter(|_| inspects).unwrap_or_default();
        Ok(ProcessOutput {
            success: stderr.is_empty(),
            code: Some(i32::from(!stderr.is_empty())),
            stdout,
            stderr: stderr.to_owned(),
        })
    }
}

fn network(kind: &str, project: &str, agent: &str, subnet: &str, containers: &str) -> String {
    format!(
        r#"{{"created":"{CREATED}","kind":"{kind}","project_id":"{project}","agent_id":"{agent}","subnets":[{{"Subnet":"{subnet}","Gateway":"10.78.0.1"}}],"containers":{{{containers}}}}}"#
    )
}

fn endpoint(id: &str, address: &str) -> String {
    format!(
        r#""{id}":{{"Name":"{id}","EndpointID":"e","MacAddress":"2a:12:8e:23:a2:7e","IPv4Address":"{address}","IPv6Address":""}}"#
    )
}

/// Docker prints `null` for a label the container does not have.
fn container(id: &str, project: &str, labels: &[(&str, &str)]) -> String {
    let label = |key: &str| {
        labels
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| *value)
    };
    serde_json::json!({
        "id": id,
        "started_at": STARTED,
        "project_id": Some(project).filter(|project| !project.is_empty()),
        "deployment_id": DEPLOYMENT,
        "replica": label("replica"),
        "replicas": label("replicas"),
        "workload_kind": label("workload_kind"),
        "process": label("process"),
        "role": label("role"),
    })
    .to_string()
}

fn node() -> ScriptedRunner {
    let endpoints = [
        endpoint("web", "10.78.0.2/24"),
        endpoint("worker", "10.78.0.3/24"),
        endpoint("job", "10.78.0.4/24"),
        endpoint("router", "10.78.0.5/24"),
        endpoint("just-removed", "10.78.0.6/24"),
        endpoint("starting", ""),
    ]
    .join(",");
    ScriptedRunner {
        networks: [
            network("project", PROJECT, AGENT, "10.78.0.0/24", &endpoints),
            network(
                "",
                "",
                "",
                "10.79.0.0/24",
                &endpoint("router", "10.79.0.2/24"),
            ),
            network("project", PROJECT, "another-agent", "10.80.0.0/24", ""),
        ]
        .join("\n"),
        containers: [
            container("web", PROJECT, &[("replica", "1"), ("replicas", "2")]),
            container(
                "worker",
                PROJECT,
                &[("workload_kind", "worker"), ("process", "queue")],
            ),
            container("job", PROJECT, &[("role", "job")]),
            container("router", "", &[]),
        ]
        .join("\n"),
        gone: None,
        commands: Mutex::new(Vec::new()),
    }
}

async fn networks(
    runner: Arc<ScriptedRunner>,
) -> Result<Vec<RuntimeNetwork>, sakala_agent_core::ports::RuntimeExecutionError> {
    let temp = TempDir::new().expect("temp directory");
    let config = DockerRuntimeConfig {
        agent_id: AGENT.to_owned(),
        workspace_root: temp.path().join("builds"),
        caddy_sites_dir: temp.path().join("sites"),
        ..DockerRuntimeConfig::default()
    };
    RuntimeExecutor::bridge_networks(&DockerRuntimeExecutor::with_runner(config, runner)).await
}

fn at(value: &str) -> OffsetDateTime {
    OffsetDateTime::parse(value, &Rfc3339).expect("time")
}

#[tokio::test]
async fn each_address_of_a_project_network_has_its_owner() {
    let runner = Arc::new(node());

    let networks = networks(Arc::clone(&runner)).await.expect("networks");

    assert_eq!(
        networks
            .iter()
            .map(|network| (network.project_id, network.subnets[0].to_string()))
            .collect::<Vec<_>>(),
        [
            (
                Some(Uuid::parse_str(PROJECT).expect("project")),
                "10.78.0.0/24".to_owned()
            ),
            (None, "10.79.0.0/24".to_owned()),
        ],
        "the network of another agent has no known owner"
    );
    let project = &networks[0];
    assert_eq!(project.created_at, at(CREATED), "to the nanosecond");
    let mut holders = project
        .holders
        .iter()
        .map(|holder| (holder.address.to_string(), holder.owner.clone()))
        .collect::<Vec<_>>();
    holders.sort_by(|a, b| a.0.cmp(&b.0));
    let workload = |replica: u32, process: Option<&str>| {
        AddressOwner::Workload(WorkloadAddress {
            deployment_id: Uuid::parse_str(DEPLOYMENT).expect("deployment"),
            replica,
            process: process.map(str::to_owned),
            started_at: at(STARTED),
        })
    };
    assert_eq!(
        holders,
        [
            ("10.78.0.2".to_owned(), workload(1, None)),
            ("10.78.0.3".to_owned(), workload(0, Some("queue"))),
            ("10.78.0.4".to_owned(), AddressOwner::Project),
            ("10.78.0.5".to_owned(), AddressOwner::Platform),
            ("10.78.0.6".to_owned(), AddressOwner::Project),
        ]
    );
    assert!(networks[1].holders.is_empty());

    let commands = runner.commands.lock().expect("commands");
    assert_eq!(commands.len(), 3);
    assert!(!commands[2].contains(".Config.Env"), "{}", commands[2]);
}

#[tokio::test]
async fn something_removed_in_between_does_not_fail_the_lookup_but_docker_does() {
    for gone in [
        "Error response from daemon: network n3 not found",
        "error: no such object: just-removed",
    ] {
        let runner = Arc::new(ScriptedRunner {
            gone: Some(gone),
            ..node()
        });
        assert_eq!(networks(runner).await.expect(gone).len(), 2);
    }

    let runner = Arc::new(ScriptedRunner {
        gone: Some("Cannot connect to the Docker daemon"),
        ..node()
    });
    assert!(networks(runner).await.is_err());
}
