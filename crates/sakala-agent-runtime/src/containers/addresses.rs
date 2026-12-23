//! Who holds which address on the node's bridge networks, for
//! `metadata.workloads.egress`.
//!
//! Three Docker calls: `docker network ls`, one `docker network inspect` with
//! the running containers of every network and their addresses, and one
//! `docker inspect` of those containers for their labels and start times. A
//! network or container removed in between is left out.

use std::{collections::HashMap, time::Duration};

use ipnet::Ipv4Net;
use sakala_agent_core::ports::{AddressHolder, AddressOwner, RuntimeNetwork, WorkloadAddress};
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use super::{
    OneOffRole,
    docker::{DEPLOYMENT_ID_LABEL, PROJECT_ID_LABEL, ROLE_LABEL_KEY},
    network::{AGENT_LABEL, NETWORK_KIND_LABEL_KEY, PROJECT_NETWORK_KIND},
    replicas::{REPLICA_LABEL, REPLICAS_LABEL, ReplicaSlot},
    workers::{PROCESS_LABEL, WORKLOAD_KIND_LABEL_KEY, process_from_labels},
};
use crate::{
    CommandSpec, NullOutputSink, ProcessRunner, RuntimeError,
    docker_json::{self, DockerRow, Go},
};

const CALL_TIMEOUT: Duration = Duration::from_secs(2);
const NETWORK_LABELS: &str = ".Labels";

/// What Docker prints when an inspected object is gone. It still prints the
/// others.
const GONE_MESSAGES: [&str; 2] = ["no such", "not found"];

#[derive(Deserialize)]
struct NetworkRow {
    created: String,
    kind: String,
    project_id: String,
    agent_id: String,
    subnets: Option<Vec<SubnetRow>>,
    containers: Option<HashMap<String, EndpointRow>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SubnetRow {
    #[serde(default)]
    subnet: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EndpointRow {
    /// Address and prefix length, such as `10.78.0.2/24`; empty without one.
    #[serde(default, rename = "IPv4Address")]
    ipv4_address: String,
}

impl DockerRow for NetworkRow {
    const FIELDS: &'static [(&'static str, Go)] = &[
        ("created", Go::Path(".Created")),
        ("kind", Go::Index(NETWORK_LABELS, NETWORK_KIND_LABEL_KEY)),
        ("project_id", Go::Index(NETWORK_LABELS, PROJECT_ID_LABEL)),
        ("agent_id", Go::Index(NETWORK_LABELS, AGENT_LABEL)),
        ("subnets", Go::Path(".IPAM.Config")),
        ("containers", Go::Path(".Containers")),
    ];
}

/// A missing label is `null` here and not `""`: the Docker CLI knows the ID as
/// `.ID`, so for `.Id` it renders the whole template from the API's JSON.
#[derive(Deserialize)]
struct HolderRow {
    id: String,
    started_at: String,
    project_id: Option<String>,
    deployment_id: Option<String>,
    replica: Option<String>,
    replicas: Option<String>,
    workload_kind: Option<String>,
    process: Option<String>,
    role: Option<String>,
}

impl DockerRow for HolderRow {
    const FIELDS: &'static [(&'static str, Go)] = &[
        ("id", Go::Path(".Id")),
        ("started_at", Go::Path(".State.StartedAt")),
        ("project_id", Go::config_label(PROJECT_ID_LABEL)),
        ("deployment_id", Go::config_label(DEPLOYMENT_ID_LABEL)),
        ("replica", Go::config_label(REPLICA_LABEL)),
        ("replicas", Go::config_label(REPLICAS_LABEL)),
        ("workload_kind", Go::config_label(WORKLOAD_KIND_LABEL_KEY)),
        ("process", Go::config_label(PROCESS_LABEL)),
        ("role", Go::config_label(ROLE_LABEL_KEY)),
    ];
}

impl HolderRow {
    /// Who the address belongs to on the network of `project`. A container
    /// without the labels of that project is the router, or something an
    /// operator attached: not the tenant's.
    fn owner(&self, project: Uuid) -> AddressOwner {
        if uuid(&self.project_id) != Some(project) {
            return AddressOwner::Platform;
        }
        let workload = (!OneOffRole::is_labelled(self.role.as_deref())).then(|| {
            Some(WorkloadAddress {
                deployment_id: uuid(&self.deployment_id)?,
                replica: ReplicaSlot::from_labels(
                    self.replica.as_deref(),
                    self.replicas.as_deref(),
                )
                .index,
                process: process_from_labels(
                    self.workload_kind.as_deref(),
                    self.process.as_deref(),
                ),
                started_at: docker_time(&self.started_at)?,
            })
        });
        workload
            .flatten()
            .map_or(AddressOwner::Project, AddressOwner::Workload)
    }
}

fn uuid(label: &Option<String>) -> Option<Uuid> {
    Uuid::parse_str(label.as_deref()?).ok()
}

/// Docker's own nanoseconds, never rounded down: that would make a container
/// look older than it is.
fn docker_time(value: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value.trim(), &Rfc3339).ok()
}

/// The bridge networks of the node, without those of projects that `agent_id`
/// does not manage.
pub(crate) async fn networks(
    runner: &dyn ProcessRunner,
    agent_id: &str,
) -> Result<Vec<RuntimeNetwork>, RuntimeError> {
    let listing = docker(["network", "ls", "--quiet", "--filter", "driver=bridge"]);
    let listed = inspected(runner, &listing, "docker network listing").await?;
    let ids = listed.split_whitespace().collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let format = NetworkRow::template();
    let inspect = docker(
        ["network", "inspect", "--format", &format]
            .into_iter()
            .chain(ids),
    );
    let networks = inspected(runner, &inspect, "docker network inspection").await?;
    let networks = docker_json::rows::<NetworkRow>(&networks)
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    let containers = networks
        .iter()
        .filter(|network| owner(network, agent_id).is_some())
        .flat_map(|network| network.containers.iter().flat_map(HashMap::keys))
        .map(String::as_str)
        .collect::<Vec<_>>();
    let holders = if containers.is_empty() {
        HashMap::new()
    } else {
        let format = HolderRow::template();
        let inspect = docker(
            ["inspect", "--type", "container", "--format", &format]
                .into_iter()
                .chain(containers),
        );
        let output = inspected(runner, &inspect, "docker address inspection").await?;
        docker_json::rows::<HolderRow>(&output)
            .filter_map(Result::ok)
            .map(|row| (row.id.clone(), row))
            .collect()
    };
    Ok(networks
        .iter()
        .filter_map(|network| runtime_network(network, agent_id, &holders))
        .collect())
}

fn owner(network: &NetworkRow, agent_id: &str) -> Option<Uuid> {
    (network.kind == PROJECT_NETWORK_KIND && network.agent_id == agent_id)
        .then(|| Uuid::parse_str(&network.project_id).ok())
        .flatten()
}

fn runtime_network(
    network: &NetworkRow,
    agent_id: &str,
    holders: &HashMap<String, HolderRow>,
) -> Option<RuntimeNetwork> {
    let project_id = owner(network, agent_id);
    if project_id.is_none() && network.kind == PROJECT_NETWORK_KIND {
        return None;
    }
    Some(RuntimeNetwork {
        project_id,
        created_at: docker_time(&network.created)?,
        subnets: network
            .subnets
            .iter()
            .flatten()
            .filter_map(|subnet| subnet.subnet.parse().ok())
            .collect(),
        holders: project_id
            .into_iter()
            .flat_map(|project| {
                network
                    .containers
                    .iter()
                    .flatten()
                    .filter_map(move |(id, endpoint)| {
                        Some(AddressHolder {
                            address: endpoint.ipv4_address.parse::<Ipv4Net>().ok()?.addr(),
                            owner: holders
                                .get(id)
                                .map_or(AddressOwner::Project, |row| row.owner(project)),
                        })
                    })
            })
            .collect(),
    })
}

fn docker<'a>(arguments: impl IntoIterator<Item = &'a str>) -> CommandSpec {
    arguments
        .into_iter()
        .fold(CommandSpec::new("docker"), CommandSpec::arg)
        .timeout(CALL_TIMEOUT)
}

/// The output of a call that may name something already gone.
async fn inspected(
    runner: &dyn ProcessRunner,
    command: &CommandSpec,
    what: &str,
) -> Result<String, RuntimeError> {
    let output = runner.run(command, &NullOutputSink).await?;
    let stderr = output.stderr.to_ascii_lowercase();
    if output.success || GONE_MESSAGES.iter().any(|gone| stderr.contains(gone)) {
        Ok(output.stdout)
    } else {
        Err(RuntimeError::Container(format!(
            "{what} failed with {}",
            crate::error::describe_exit(output.code)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker_json::assert_template_keys;

    #[test]
    fn every_template_prints_the_keys_its_row_reads() {
        assert_template_keys::<NetworkRow>();
        assert_template_keys::<HolderRow>();
    }
}
