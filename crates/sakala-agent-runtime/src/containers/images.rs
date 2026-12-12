//! Chooses which Sakala images garbage collection may remove, and which image
//! a successful deployment marks as the previous one.
//!
//! Every deployment image carries its own tag, so an old image never becomes
//! dangling and `docker image prune` without `-a` never removes it. Selection
//! therefore works on tagged images, per project, and keeps what a project still
//! needs: every image a container uses and the previous image, the one a
//! rollback starts from without a build. A deployment marks that image with the
//! extra tag [`PREVIOUS_IMAGE_TAG`] in the project's own repository; it keeps
//! its original tag, so reuse still finds it under the computed name. A project
//! without any container needs none of its images once they are older than a
//! grace period, which is how images of a deleted project leave the node.
//!
//! Only an image labelled with a valid project whose every name is
//! `sakala/project-<that project>:<tag>` is ever chosen or tagged. One
//! exception for garbage collection: an image without any project label whose
//! every name is in one project's repository counts as that project's
//! ([`adopt_unlabelled_images`]). Railpack images that earlier Agents built
//! carry no labels at all, because Railpack's frontend ignores them, and
//! nothing else would ever collect them. Such an image is never tagged as the
//! previous one.

use std::collections::{BTreeMap, HashSet};

use serde::Deserialize;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use crate::{
    RuntimeError,
    builders::image_labels::{DEPLOYMENT_ID_LABEL, PROJECT_ID_LABEL},
    containers::{FilesImages, OneOffRole, ServedImage, docker::ROLE_LABEL_KEY},
    docker_json::{self, DockerRow, Go},
};

/// Tag, in the project's repository, of the image the last successful
/// deployment replaced. Moving it never removes an image by itself: the image
/// it leaves keeps its own tag.
pub const PREVIOUS_IMAGE_TAG: &str = "previous";

/// The repository every image of `project_id` is named in.
#[must_use]
pub fn project_repository(project_id: Uuid) -> String {
    format!("{PROJECT_REPOSITORY_PREFIX}{project_id}")
}

/// Every project repository starts with this.
const PROJECT_REPOSITORY_PREFIX: &str = "sakala/project-";

/// `sakala/project-<project_id>:previous`.
#[must_use]
pub fn previous_image_reference(project_id: Uuid) -> String {
    format!("{}:{PREVIOUS_IMAGE_TAG}", project_repository(project_id))
}

/// `docker image ls --no-trunc` prints one row per tag, and `<none>` for a
/// dangling image.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct ImageListRow {
    id: String,
    repository: String,
    tag: String,
}

impl DockerRow for ImageListRow {
    const FIELDS: &'static [(&'static str, Go)] = &[
        ("id", Go::Path(".ID")),
        ("repository", Go::Path(".Repository")),
        ("tag", Go::Path(".Tag")),
    ];
}

/// `docker image ls` has no field for labels, so they come from inspect: the
/// whole config. Not `.Config.Labels`: when one `docker image inspect` names
/// several images, Docker 29.10 fails the whole command with `map has no entry
/// for key "Labels"` for an image without any label, such as a Railpack image
/// of an earlier Agent, whether the field is read with `index` or `json`.
#[derive(Deserialize)]
pub(crate) struct ImageInspectRow {
    id: String,
    created: String,
    #[serde(default)]
    size: Option<u64>,
    /// Read on its own, so an unreadable config keeps its own message.
    config: serde_json::Value,
}

impl DockerRow for ImageInspectRow {
    const FIELDS: &'static [(&'static str, Go)] = &[
        ("id", Go::Path(".Id")),
        ("created", Go::Path(".Created")),
        ("size", Go::Path(".Size")),
        ("config", Go::Path(".Config")),
    ];
}
/// Every label of one image as a JSON object, or `null` when it has none. JSON,
/// because a label value may hold a tab or a newline.
pub(crate) const IMAGE_LABELS_FORMAT: &str = "{{json .Config.Labels}}";
/// What `docker image inspect` reports, in any letter case, for a reference the
/// node has no image under.
pub(crate) const NO_SUCH_IMAGE: &str = "no such image";
/// The image ID a container runs, whatever tag it was started with, and the
/// project the container belongs to, `""` without the label.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct ContainerImageRow {
    image: String,
    project_id: String,
}

impl DockerRow for ContainerImageRow {
    const FIELDS: &'static [(&'static str, Go)] = &[
        ("image", Go::Path(".Image")),
        ("project_id", Go::config_label(PROJECT_ID_LABEL)),
    ];
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListedImage {
    pub id: String,
    /// `repository:tag` names. Empty for a dangling image.
    pub references: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InspectedImage {
    pub id: String,
    pub project_id: Option<Uuid>,
    /// The image has no project label at all, as opposed to one that names no
    /// valid project. Only such an image may be adopted by its names.
    pub unlabelled: bool,
    pub deployment_id: Option<Uuid>,
    pub created: OffsetDateTime,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StaleImage {
    pub id: String,
    pub references: Vec<String>,
    pub project_id: Uuid,
    pub deployment_id: Option<Uuid>,
    /// Docker's size for the whole image, shared layers included.
    pub size_bytes: u64,
}

/// What the host's containers hold on to, Sakala's or not, in any state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ContainerUsage {
    /// Image IDs some container was created from.
    pub images: HashSet<String>,
    /// Projects that still have at least one container.
    pub projects: HashSet<Uuid>,
}

impl ContainerUsage {
    /// Counts each image a route serves files from as used, and its project
    /// as one with a container: a project served as files keeps its live and
    /// previous images like one served by containers.
    pub(crate) fn add_served(&mut self, served: impl IntoIterator<Item = ServedImage>) {
        for image in served {
            self.images.insert(image.image_id);
            self.projects.insert(image.project_id);
        }
    }
}

/// Reads the [`ContainerImageRow`] lines. A line that is not such a row
/// holds on to nothing.
pub(crate) fn parse_container_usage(stdout: &str) -> ContainerUsage {
    let mut usage = ContainerUsage::default();
    for row in docker_json::rows::<ContainerImageRow>(stdout).filter_map(Result::ok) {
        let image = row.image.trim();
        if !image.is_empty() {
            usage.images.insert(image.to_owned());
        }
        if let Ok(project) = Uuid::parse_str(row.project_id.trim()) {
            usage.projects.insert(project);
        }
    }
    usage
}

/// Reads the [`ImageListRow`] lines. A line that is not such a row is skipped
/// like one without an ID.
pub(crate) fn parse_image_list(stdout: &str) -> Vec<ListedImage> {
    let mut images: Vec<ListedImage> = Vec::new();
    for row in docker_json::rows::<ImageListRow>(stdout).filter_map(Result::ok) {
        let id = row.id.trim().to_owned();
        let repository = row.repository.trim();
        let tag = row.tag.trim();
        if id.is_empty() {
            continue;
        }
        let reference = (repository != "<none>" && tag != "<none>" && !repository.is_empty())
            .then(|| format!("{repository}:{tag}"));
        if let Some(existing) = images.iter_mut().find(|image| image.id == id) {
            existing.references.extend(reference);
        } else {
            images.push(ListedImage {
                id,
                references: reference.into_iter().collect(),
            });
        }
    }
    images
}

/// Reads what [`IMAGE_LABELS_FORMAT`] prints for one image.
pub(crate) fn parse_image_labels(stdout: &str) -> Result<BTreeMap<String, String>, RuntimeError> {
    serde_json::from_str::<Option<BTreeMap<String, String>>>(stdout.trim())
        .map(Option::unwrap_or_default)
        .map_err(|error| {
            RuntimeError::Container(format!(
                "docker image inspect returned unreadable labels: {error}"
            ))
        })
}

/// The labels in what `{{json .Config}}` prints. An image without labels has
/// no `Labels` key, or `null`.
fn parse_config_labels(
    config: serde_json::Value,
) -> Result<BTreeMap<String, String>, RuntimeError> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(rename = "Labels", default)]
        labels: Option<BTreeMap<String, String>>,
    }
    serde_json::from_value::<Config>(config)
        .map(|config| config.labels.unwrap_or_default())
        .map_err(|error| {
            RuntimeError::Container(format!(
                "docker image inspect returned an unreadable image config: {error}"
            ))
        })
}

/// Reads the [`ImageInspectRow`] lines. Any line that is not such a row
/// fails the whole inspection.
pub(crate) fn parse_image_inspect(stdout: &str) -> Result<Vec<InspectedImage>, RuntimeError> {
    docker_json::rows::<ImageInspectRow>(stdout)
        .map(|row| {
            let row = row.map_err(|_| {
                RuntimeError::Container(
                    "docker image inspect returned an unknown format".to_owned(),
                )
            })?;
            let created = OffsetDateTime::parse(row.created.trim(), &Rfc3339).map_err(|error| {
                RuntimeError::Container(format!(
                    "Docker returned an invalid image creation timestamp: {error}"
                ))
            })?;
            let labels = parse_config_labels(row.config)?;
            let uuid = |key: &str| {
                labels
                    .get(key)
                    .and_then(|value| Uuid::parse_str(value).ok())
            };
            Ok(InspectedImage {
                id: row.id.trim().to_owned(),
                project_id: uuid(PROJECT_ID_LABEL),
                unlabelled: !labels.contains_key(PROJECT_ID_LABEL),
                deployment_id: uuid(DEPLOYMENT_ID_LABEL),
                created,
                size_bytes: row.size.unwrap_or(0),
            })
        })
        .collect()
}

/// The project whose repository every name of an image is in, when the names
/// are exactly `sakala/project-<project>:<tag>` as [`project_repository`] writes
/// them. `None` for a dangling image, or one with any name outside a single
/// project's repository.
pub(crate) fn repository_project(references: &[String]) -> Option<Uuid> {
    let mut project = None;
    for reference in references {
        let (repository, tag) = reference.rsplit_once(':')?;
        let id = Uuid::parse_str(repository.strip_prefix(PROJECT_REPOSITORY_PREFIX)?).ok()?;
        if tag.is_empty()
            || project_repository(id) != repository
            || *project.get_or_insert(id) != id
        {
            return None;
        }
    }
    project
}

/// `all` lists every image of the node with all its names. Adds to `labelled`
/// each image of `all` not in it that has a name in a project's repository, or
/// in `project_id`'s when given, so the unlabelled ones can be adopted.
pub(crate) fn with_named_images(
    mut labelled: Vec<ListedImage>,
    all: Vec<ListedImage>,
    project_id: Option<Uuid>,
) -> Vec<ListedImage> {
    let prefix = project_id.map_or_else(
        || PROJECT_REPOSITORY_PREFIX.to_owned(),
        |project_id| format!("{}:", project_repository(project_id)),
    );
    for image in all {
        let named = image
            .references
            .iter()
            .any(|reference| reference.starts_with(&prefix));
        if named && !labelled.iter().any(|listed| listed.id == image.id) {
            labelled.push(image);
        }
    }
    labelled
}

/// Gives each image without any project label the project of its names, when
/// [`repository_project`] finds one. Everything else stays as it is.
pub(crate) fn adopt_unlabelled_images(listed: &[ListedImage], inspected: &mut [InspectedImage]) {
    for image in inspected
        .iter_mut()
        .filter(|image| image.unlabelled && image.project_id.is_none())
    {
        image.project_id = listed
            .iter()
            .find(|listed| listed.id == image.id)
            .and_then(|listed| repository_project(&listed.references));
    }
}

/// How long images of a project without any container are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Retention {
    /// A project without containers keeps only images younger than this.
    pub orphaned_grace: Duration,
}

/// Per project with a container, keeps every image a container uses, in any
/// state, and the previous image: the one tagged [`PREVIOUS_IMAGE_TAG`], or,
/// when no image carries that tag yet (images of an older Agent), the newest
/// image older than the newest one in use, or the newest image when no
/// container uses any. Age protects none of them: a deployment still between
/// build and start holds its project, and garbage collection leaves a held
/// project alone.
///
/// A project with no container at all, and none of whose images a container
/// uses, keeps only what is younger than `orphaned_grace`: its newest and
/// previous images go too, since nothing will roll back to them.
pub(crate) fn select_stale_images(
    listed: &[ListedImage],
    inspected: &[InspectedImage],
    usage: &ContainerUsage,
    now: OffsetDateTime,
    retention: Retention,
) -> Vec<StaleImage> {
    let mut projects: BTreeMap<Uuid, Vec<&InspectedImage>> = BTreeMap::new();
    for image in inspected {
        if let Some(project_id) = image.project_id {
            projects.entry(project_id).or_default().push(image);
        }
    }
    let in_use = &usage.images;
    let mut stale = Vec::new();
    for (project_id, mut images) in projects {
        images.sort_by(|left, right| {
            right
                .created
                .cmp(&left.created)
                .then_with(|| left.id.cmp(&right.id))
        });
        let orphaned = !usage.projects.contains(&project_id)
            && !images.iter().any(|image| in_use.contains(&image.id));
        if orphaned {
            for image in images {
                if now - image.created >= retention.orphaned_grace {
                    stale.extend(stale_image(listed, image, project_id));
                }
            }
            continue;
        }
        let previous = tagged_previous(listed, &images, project_id)
            .or_else(|| untagged_previous(&images, in_use));
        for image in images {
            let kept = in_use.contains(&image.id) || previous.as_deref() == Some(image.id.as_str());
            if !kept {
                stale.extend(stale_image(listed, image, project_id));
            }
        }
    }
    stale
}

/// The image of the project that carries `sakala/project-<project>:previous`.
/// Docker gives one reference to one image, so there is at most one.
fn tagged_previous(
    listed: &[ListedImage],
    images: &[&InspectedImage],
    project_id: Uuid,
) -> Option<String> {
    let reference = previous_image_reference(project_id);
    images
        .iter()
        .find(|image| {
            listed
                .iter()
                .any(|listed| listed.id == image.id && listed.references.contains(&reference))
        })
        .map(|image| image.id.clone())
}

/// The rule before the previous tag existed: the newest image older than the
/// newest one in use, or the newest image when no container uses any.
/// `images` is sorted newest first.
fn untagged_previous(images: &[&InspectedImage], in_use: &HashSet<String>) -> Option<String> {
    let newest_in_use = images
        .iter()
        .find(|image| in_use.contains(&image.id))
        .map(|image| image.created);
    images
        .iter()
        .find(|image| {
            !in_use.contains(&image.id) && newest_in_use.is_none_or(|active| image.created < active)
        })
        .map(|image| image.id.clone())
}

/// One container of a project as the post-deployment image step sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProjectContainer {
    /// Without Docker's leading `/`.
    pub name: String,
    /// The image ID the container was created from.
    pub image: String,
    pub running: bool,
    pub created: OffsetDateTime,
    /// A release or job container, which inherits the image's labels but
    /// is no workload of the project.
    pub one_off: bool,
}

/// `docker container inspect` of every container of a project, for
/// [`parse_project_containers`]. The one-off role is empty for a workload.
#[derive(Deserialize)]
pub(crate) struct ProjectContainerRow {
    name: String,
    image: String,
    running: bool,
    created: String,
    #[serde(default)]
    role: String,
}

impl DockerRow for ProjectContainerRow {
    const FIELDS: &'static [(&'static str, Go)] = &[
        ("name", Go::Path(".Name")),
        ("image", Go::Path(".Image")),
        ("running", Go::Path(".State.Running")),
        ("created", Go::Path(".Created")),
        ("role", Go::config_label(ROLE_LABEL_KEY)),
    ];
}

/// Reads the [`ProjectContainerRow`] lines. Any line that is not such a row
/// fails the whole inspection.
pub(crate) fn parse_project_containers(
    stdout: &str,
) -> Result<Vec<ProjectContainer>, RuntimeError> {
    docker_json::rows::<ProjectContainerRow>(stdout)
        .map(|row| {
            let row = row.map_err(|_| {
                RuntimeError::Container(
                    "docker container inspect returned an unknown format".to_owned(),
                )
            })?;
            let created = OffsetDateTime::parse(row.created.trim(), &Rfc3339).map_err(|error| {
                RuntimeError::Container(format!(
                    "Docker returned an invalid container creation timestamp: {error}"
                ))
            })?;
            Ok(ProjectContainer {
                name: row.name.trim().trim_start_matches('/').to_owned(),
                image: row.image.trim().to_owned(),
                running: row.running,
                created,
                one_off: OneOffRole::is_labelled(Some(&row.role)),
            })
        })
        .collect()
}

/// The image a deployment that just went live replaced, which becomes the
/// project's previous image, or `None` when the previous image stays as it is.
///
/// `current` names the new deployment's replicas. The replaced deployment is
/// what else of the project runs, or, when nothing else runs (a sleeping
/// project), what else exists; its newest container decides. When that image
/// is one the new deployment runs, the deployment reused the live image (a
/// configuration redeploy), and the previous image does not move. A first
/// deployment replaces nothing.
#[cfg(test)]
pub(crate) fn replaced_image(
    containers: &[ProjectContainer],
    current: &[String],
) -> Option<String> {
    replaced_image_with_files(containers, current, FilesImages::default())
}

/// [`replaced_image`] when routes that serve files are in play. The image the
/// new deployment serves files from counts as live, like an image `current`
/// runs. When the replaced route served files, its image is the replaced one,
/// whatever containers a failed cleanup left behind: the route is what served
/// last.
pub(crate) fn replaced_image_with_files(
    containers: &[ProjectContainer],
    current: &[String],
    files: FilesImages<'_>,
) -> Option<String> {
    let live = containers
        .iter()
        .filter(|container| current.contains(&container.name))
        .map(|container| container.image.as_str())
        .chain(files.live)
        .collect::<HashSet<_>>();
    let replaced = containers
        .iter()
        .filter(|container| !current.contains(&container.name))
        .collect::<Vec<_>>();
    let any_running = replaced.iter().any(|container| container.running);
    files
        .replaced
        .map(str::to_owned)
        .or_else(|| {
            replaced
                .into_iter()
                .filter(|container| container.running || !any_running)
                .max_by(|left, right| {
                    left.created
                        .cmp(&right.created)
                        .then_with(|| left.name.cmp(&right.name))
                })
                .map(|container| container.image.clone())
        })
        .filter(|image| !live.contains(image.as_str()))
}

/// The names of `image_id` when it may carry the previous tag of
/// `project_id`: it is labelled with that project (the listing is filtered by
/// that label) and every name it has is in that project's repository.
pub(crate) fn owned_references(
    listed: &[ListedImage],
    image_id: &str,
    project_id: Uuid,
) -> Option<Vec<String>> {
    let prefix = format!("{}:", project_repository(project_id));
    let references = listed
        .iter()
        .find(|listed| listed.id == image_id)
        .map(|listed| listed.references.clone())
        .unwrap_or_default();
    let owned = !references.is_empty()
        && references
            .iter()
            .all(|reference| reference.len() > prefix.len() && reference.starts_with(&prefix));
    owned.then_some(references)
}

/// Every image of one project that no container uses, whatever its age. For a
/// project that was deleted, after its containers were removed.
pub(crate) fn select_project_images(
    listed: &[ListedImage],
    inspected: &[InspectedImage],
    usage: &ContainerUsage,
    project_id: Uuid,
) -> Vec<StaleImage> {
    inspected
        .iter()
        .filter(|image| image.project_id == Some(project_id))
        .filter(|image| !usage.images.contains(&image.id))
        .filter_map(|image| stale_image(listed, image, project_id))
        .collect()
}

/// `None` unless every name of the image is `sakala/project-<project_id>:<tag>`,
/// so an image someone tagged elsewhere, or a dangling one, is never removed.
///
/// The previous tag comes first among the names: `docker image rm` untags
/// one name after another, and when a container started using the image in
/// the meantime Docker refuses only the last one, so the image keeps its
/// original name, the one reuse looks it up under.
fn stale_image(
    listed: &[ListedImage],
    image: &InspectedImage,
    project_id: Uuid,
) -> Option<StaleImage> {
    if image.project_id != Some(project_id) {
        return None;
    }
    let previous = previous_image_reference(project_id);
    let mut references = owned_references(listed, &image.id, project_id)?;
    references.sort_by_key(|reference| *reference != previous);
    Some(StaleImage {
        id: image.id.clone(),
        references,
        project_id,
        deployment_id: image.deployment_id,
        size_bytes: image.size_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = "11111111-1111-4111-8111-111111111111";
    const OTHER: &str = "33333333-3333-4333-8333-333333333333";

    fn at(timestamp: &str) -> OffsetDateTime {
        OffsetDateTime::parse(timestamp, &Rfc3339).expect("timestamp")
    }

    /// One JSON row per line, as the templates of this module print them.
    fn lines(rows: &[serde_json::Value]) -> String {
        rows.iter().map(|row| format!("{row}\n")).collect()
    }

    /// An [`ImageInspectRow`] line.
    fn inspect_row(
        id: &str,
        created: &str,
        size: u64,
        config: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({"id": id, "created": created, "size": size, "config": config})
    }

    #[test]
    fn reads_image_labels_including_none_at_all() {
        let labels = parse_image_labels(
            "{\"dev.sakala.builder\":\"railpack\",\"dev.sakala.package-directory\":\"apps/web\"}\n",
        )
        .expect("labels");
        assert_eq!(labels["dev.sakala.builder"], "railpack");
        assert_eq!(labels["dev.sakala.package-directory"], "apps/web");
        assert!(parse_image_labels("null\n").expect("no labels").is_empty());
        assert!(parse_image_labels("<no value>").is_err());
    }

    /// The values Docker 29.9.3 (containerd image store) printed with the
    /// earlier tab-separated formats, as the JSON rows of this module.
    #[test]
    fn parses_what_docker_prints() {
        let row = |id: &str, repository: &str, tag: &str| serde_json::json!({"id": id, "repository": repository, "tag": tag});
        let listed = parse_image_list(&lines(&[
            row(
                "sha256:f03e71043c3b79a782101af9f6721ea5c8a5d13c4cd6000a16149f975471536d",
                "sakala-agentfix/gc",
                "nolabel",
            ),
            row(
                "sha256:09828b7b816011b44621fb15f0d96a8d9df465225684dc33059a5a9ba87691df",
                "sakala/project-11111111-1111-4111-8111-111111111111",
                "0123456789ab-22222222",
            ),
            row(
                "sha256:09828b7b816011b44621fb15f0d96a8d9df465225684dc33059a5a9ba87691df",
                "sakala/project-11111111-1111-4111-8111-111111111111",
                "other",
            ),
            row("sha256:aa", "<none>", "<none>"),
        ]));
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[1].references.len(), 2);
        assert!(listed[2].references.is_empty());

        // Shaped like what Docker 29.10 (containerd image store) prints for
        // one command naming three images: a Sakala image, an image with only
        // other labels, and one without any label at all.
        let inspected = parse_image_inspect(&lines(&[
            inspect_row(
                "sha256:09828b7b816011b44621fb15f0d96a8d9df465225684dc33059a5a9ba87691df",
                "2026-11-11T07:06:15.079750824+07:00",
                243_473_312,
                serde_json::json!({"Cmd": ["sh"], "Labels": {
                    "dev.sakala.deployment-id": "22222222-2222-4222-8222-222222222222",
                    "dev.sakala.managed": "true",
                    "dev.sakala.project-id": "11111111-1111-4111-8111-111111111111",
                }}),
            ),
            inspect_row(
                "sha256:86deaf5e3d3408a6ccec08fbb79989783dd26e206ae10bcf78a801dc8c9ab794",
                "2026-05-12T21:45:14.04652884Z",
                88_649_265,
                serde_json::json!({"Env": ["A=b\tc"], "Labels": {"org.opencontainers.image.title": "Caddy"}}),
            ),
            inspect_row(
                "sha256:a7dbc319b1438115a207e11930dc4bb3e643dcb3ec0bdd694bb36cd8fad289ec",
                "2024-09-26T21:31:42Z",
                6_767_335,
                serde_json::json!({"Cmd": ["sh"], "Env": ["PATH=/bin"]}),
            ),
        ]))
        .expect("inspect output");
        assert_eq!(
            inspected[0].project_id,
            Some(Uuid::parse_str(PROJECT).expect("uuid"))
        );
        assert_eq!(
            inspected[0].deployment_id,
            Some(Uuid::parse_str("22222222-2222-4222-8222-222222222222").expect("uuid"))
        );
        assert_eq!(inspected[0].created, at("2026-11-11T00:06:15.079750824Z"));
        assert_eq!(inspected[0].size_bytes, 243_473_312);
        let unlabelled = inspected
            .iter()
            .map(|image| (image.project_id.is_some(), image.unlabelled))
            .collect::<Vec<_>>();
        assert_eq!(unlabelled, [(true, false), (false, true), (false, true)]);
        assert!(parse_image_inspect(r#"{"id":"sha256:x","created":"only-two-fields"}"#).is_err());
        assert!(
            parse_image_inspect(
                r#"{"id":"sha256:x","created":"2026-01-01T00:00:00Z","size":1,"config":null}"#
            )
            .is_err()
        );
        assert!(parse_image_inspect("sha256:x\t2026-01-01T00:00:00Z\t1\t{}\n").is_err());
    }

    /// Captured from Docker 29.10.0 on 2026-11-30 with the templates this
    /// module builds: a committed Sakala-labelled image and `caddy:2-alpine`.
    const CAPTURED_IMAGE_LIST: &str = "{\"id\":\"sha256:244237a4d8bfc58326ca7a7aa3fea13d234333f76975d280b5a4e56df52b786c\",\"repository\":\"sakala-fixture/project-ff66ed4a-6303-4be6-8ef4-63c28b112680\",\"tag\":\"fixture-tag\"}\n\
        {\"id\":\"sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0\",\"repository\":\"caddy\",\"tag\":\"2-alpine\"}\n";
    const CAPTURED_IMAGE_INSPECT: [&str; 2] = [
        r#"{"id":"sha256:244237a4d8bfc58326ca7a7aa3fea13d234333f76975d280b5a4e56df52b786c","created":"2026-11-30T19:27:57.912359484+07:00","size":91673744,"config":{"Cmd":["300"],"Entrypoint":["sleep"],"Env":["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin","CADDY_VERSION=v2.11.9","XDG_CONFIG_HOME=/config","XDG_DATA_HOME=/data"],"ExposedPorts":{"2019/tcp":{},"443/tcp":{},"443/udp":{},"80/tcp":{}},"Labels":{"dev.sakala.command-id":"b3c8cb55-3bc8-4725-a004-e69d9917d40b","dev.sakala.deployment-id":"4f1f21ef-730d-42d5-a46d-d965353cb993","dev.sakala.domain":"portfolio.run.sakala.localhost","dev.sakala.log-max-batch-lines":"20","dev.sakala.log-max-line-length":"1024","dev.sakala.log-max-total-bytes":"65536","dev.sakala.managed":"true","dev.sakala.port":"3000","dev.sakala.project-id":"ff66ed4a-6303-4be6-8ef4-63c28b112680","dev.sakala.replica":"1","dev.sakala.replicas":"3","org.opencontainers.image.description":"a powerful, enterprise-ready, open source web server with automatic HTTPS written in Go","org.opencontainers.image.documentation":"https://caddyserver.com/docs","org.opencontainers.image.licenses":"Apache-2.0","org.opencontainers.image.source":"https://github.com/caddyserver/caddy-docker","org.opencontainers.image.title":"Caddy","org.opencontainers.image.url":"https://caddyserver.com","org.opencontainers.image.vendor":"Light Code Labs","org.opencontainers.image.version":"v2.11.9"},"WorkingDir":"/srv"}}"#,
        r#"{"id":"sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0","created":"2026-11-05T19:37:08.620385055Z","size":91673747,"config":{"Cmd":["caddy","run","--config","/etc/caddy/Caddyfile","--adapter","caddyfile"],"Env":["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin","CADDY_VERSION=v2.11.9","XDG_CONFIG_HOME=/config","XDG_DATA_HOME=/data"],"ExposedPorts":{"2019/tcp":{},"443/tcp":{},"443/udp":{},"80/tcp":{}},"Labels":{"org.opencontainers.image.description":"a powerful, enterprise-ready, open source web server with automatic HTTPS written in Go","org.opencontainers.image.documentation":"https://caddyserver.com/docs","org.opencontainers.image.licenses":"Apache-2.0","org.opencontainers.image.source":"https://github.com/caddyserver/caddy-docker","org.opencontainers.image.title":"Caddy","org.opencontainers.image.url":"https://caddyserver.com","org.opencontainers.image.vendor":"Light Code Labs","org.opencontainers.image.version":"v2.11.9"},"WorkingDir":"/srv"}}"#,
    ];

    #[test]
    fn every_template_prints_the_keys_its_row_reads() {
        docker_json::assert_template_keys::<ImageListRow>();
        docker_json::assert_template_keys::<ImageInspectRow>();
        docker_json::assert_template_keys::<ContainerImageRow>();
        docker_json::assert_template_keys::<ProjectContainerRow>();
    }

    #[test]
    fn reads_the_images_docker_prints() {
        let listed = parse_image_list(CAPTURED_IMAGE_LIST);
        assert_eq!(
            listed[0].references,
            ["sakala-fixture/project-ff66ed4a-6303-4be6-8ef4-63c28b112680:fixture-tag"]
        );
        assert_eq!(listed[1].references, ["caddy:2-alpine"]);

        let inspected =
            parse_image_inspect(&CAPTURED_IMAGE_INSPECT.join("\n")).expect("inspect output");
        assert_eq!(
            inspected[0].project_id,
            Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680").ok()
        );
        assert_eq!(
            inspected[0].deployment_id,
            Uuid::parse_str("4f1f21ef-730d-42d5-a46d-d965353cb993").ok()
        );
        assert_eq!(inspected[0].created, at("2026-11-30T12:27:57.912359484Z"));
        assert_eq!(inspected[0].size_bytes, 91_673_744);
        assert_eq!(
            (inspected[1].project_id, inspected[1].unlabelled),
            (None, true)
        );
    }

    /// Captured from Docker 29.10.0 on 2026-11-30 with the templates this
    /// module builds: a container with a project label, one without, a job,
    /// and a stopped container.
    const CAPTURED_CONTAINER_IMAGES: &str = "{\"image\":\"sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0\",\"project_id\":\"ff66ed4a-6303-4be6-8ef4-63c28b112680\"}\n\
        {\"image\":\"sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0\",\"project_id\":\"\"}\n";
    const CAPTURED_PROJECT_CONTAINERS: &str = "{\"name\":\"/sakala-fixture-web\",\"image\":\"sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0\",\"running\":true,\"created\":\"2026-11-30T12:27:37.810705632Z\",\"role\":\"\"}\n\
        {\"name\":\"/sakala-fixture-job\",\"image\":\"sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0\",\"running\":true,\"created\":\"2026-11-30T12:27:39.797633267Z\",\"role\":\"job\"}\n\
        {\"name\":\"/sakala-fixture-oom\",\"image\":\"sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0\",\"running\":false,\"created\":\"2026-11-30T12:27:45.679656207Z\",\"role\":\"\"}\n";

    #[test]
    fn reads_the_containers_docker_prints() {
        let usage = parse_container_usage(CAPTURED_CONTAINER_IMAGES);
        assert_eq!(
            usage,
            ContainerUsage {
                images: HashSet::from([
                    "sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0"
                        .to_owned()
                ]),
                projects: HashSet::from([
                    Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680").expect("uuid")
                ]),
            }
        );

        let containers = parse_project_containers(CAPTURED_PROJECT_CONTAINERS).expect("containers");
        let read = containers
            .iter()
            .map(|container| {
                (
                    container.name.as_str(),
                    container.running,
                    container.one_off,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            read,
            [
                ("sakala-fixture-web", true, false),
                ("sakala-fixture-job", true, true),
                ("sakala-fixture-oom", false, false),
            ]
        );
        assert_eq!(containers[0].created, at("2026-11-30T12:27:37.810705632Z"));
    }

    fn image(id: &str, project: &str, created: &str) -> InspectedImage {
        InspectedImage {
            id: id.to_owned(),
            project_id: Uuid::parse_str(project).ok(),
            unlabelled: false,
            deployment_id: None,
            created: at(created),
            size_bytes: 10,
        }
    }

    /// Names every image the way a deployment does.
    fn listed(inspected: &[InspectedImage]) -> Vec<ListedImage> {
        inspected
            .iter()
            .map(|image| ListedImage {
                id: image.id.clone(),
                references: vec![format!(
                    "sakala/project-{}:{}",
                    image
                        .project_id
                        .map_or_else(|| "none".to_owned(), |id| id.to_string()),
                    image.id
                )],
            })
            .collect()
    }

    fn usage(images: &[&str], projects: &[&str]) -> ContainerUsage {
        ContainerUsage {
            images: images.iter().map(|id| (*id).to_owned()).collect(),
            projects: projects
                .iter()
                .map(|id| Uuid::parse_str(id).expect("uuid"))
                .collect(),
        }
    }

    const RETENTION: Retention = Retention {
        orphaned_grace: Duration::days(1),
    };

    fn chosen(stale: &[StaleImage]) -> Vec<&str> {
        stale.iter().map(|image| image.id.as_str()).collect()
    }

    #[test]
    fn reads_the_image_and_project_of_every_container() {
        let usage = parse_container_usage(&format!(
            "{}\n\nnot a row\n",
            lines(&[
                serde_json::json!({"image": "sha256:a", "project_id": PROJECT}),
                serde_json::json!({"image": "sha256:b", "project_id": "not-a-uuid"}),
                serde_json::json!({"image": "sha256:c", "project_id": ""}),
                serde_json::json!({"image": "sha256:d"}),
            ])
        ));
        assert_eq!(usage.images.len(), 4);
        assert_eq!(
            usage.projects,
            HashSet::from([Uuid::parse_str(PROJECT).expect("uuid")])
        );
    }

    #[test]
    fn keeps_the_active_and_the_previous_image_of_each_project() {
        let inspected = [
            image("oldest", PROJECT, "2026-01-01T00:00:00Z"),
            image("previous", PROJECT, "2026-01-02T00:00:00Z"),
            image("active", PROJECT, "2026-01-03T00:00:00Z"),
            image("failed-later", PROJECT, "2026-01-04T00:00:00Z"),
            image("other-old", OTHER, "2026-01-01T00:00:00Z"),
            image("other-newest", OTHER, "2026-01-02T00:00:00Z"),
            image("unowned", "not-a-uuid", "2020-01-01T00:00:00Z"),
        ];
        // OTHER still has a container, just not on any of these images.
        let stale = select_stale_images(
            &listed(&inspected),
            &inspected,
            &usage(&["active", "sha256:elsewhere"], &[OTHER]),
            at("2026-02-01T00:00:00Z"),
            RETENTION,
        );
        assert_eq!(chosen(&stale), ["failed-later", "oldest", "other-old"]);
        assert_eq!(
            stale[1].references,
            [format!("sakala/project-{PROJECT}:oldest")]
        );
    }

    /// Before the previous tag, every image younger than seven days stayed.
    #[test]
    fn age_no_longer_protects_an_image_of_a_project_with_containers() {
        let inspected = [
            image("old", PROJECT, "2026-01-31T00:00:00Z"),
            image("recent", PROJECT, "2026-01-31T22:00:00Z"),
            image("newest", PROJECT, "2026-01-31T23:00:00Z"),
        ];
        let stale = select_stale_images(
            &listed(&inspected),
            &inspected,
            &usage(&["newest"], &[PROJECT]),
            at("2026-02-01T00:00:00Z"),
            RETENTION,
        );
        // `recent` is the previous image by the rule for untagged images.
        assert_eq!(chosen(&stale), ["old"]);
    }

    #[test]
    fn every_image_in_use_is_kept_even_when_old() {
        let inspected = [
            image("a", PROJECT, "2026-01-01T00:00:00Z"),
            image("b", PROJECT, "2026-01-02T00:00:00Z"),
        ];
        let stale = select_stale_images(
            &listed(&inspected),
            &inspected,
            &usage(&["a", "b"], &[]),
            at("2027-01-01T00:00:00Z"),
            Retention {
                orphaned_grace: Duration::ZERO,
            },
        );
        assert!(stale.is_empty());
    }

    /// A deleted project leaves no container behind, so the active-and-previous
    /// rule would keep its last two images forever.
    #[test]
    fn a_project_without_containers_loses_every_image_past_the_grace_period() {
        let inspected = [
            image("gone-old", PROJECT, "2026-01-01T00:00:00Z"),
            image("gone-newest", PROJECT, "2026-01-30T00:00:00Z"),
            image("gone-fresh", PROJECT, "2026-01-31T12:00:00Z"),
            image("kept-old", OTHER, "2026-01-01T00:00:00Z"),
            image("kept-newest", OTHER, "2026-01-02T00:00:00Z"),
        ];
        let stale = select_stale_images(
            &listed(&inspected),
            &inspected,
            &usage(&[], &[OTHER]),
            at("2026-02-01T00:00:00Z"),
            RETENTION,
        );
        // OTHER keeps its newest image as the previous deployment.
        assert_eq!(chosen(&stale), ["gone-newest", "gone-old", "kept-old"]);
    }

    #[test]
    fn a_container_on_any_image_of_the_project_keeps_the_normal_rule() {
        let inspected = [
            image("previous", PROJECT, "2026-01-01T00:00:00Z"),
            image("held", PROJECT, "2026-01-02T00:00:00Z"),
        ];
        // Started by hand, without Sakala's labels. As an orphan the project
        // would lose `previous`; with a container it is kept for rollback.
        let stale = select_stale_images(
            &listed(&inspected),
            &inspected,
            &usage(&["held"], &[]),
            at("2026-02-01T00:00:00Z"),
            RETENTION,
        );
        assert!(stale.is_empty(), "{:?}", chosen(&stale));
    }

    #[test]
    fn an_image_with_a_name_outside_the_project_repository_is_never_chosen() {
        let inspected = [
            image("retagged", PROJECT, "2026-01-01T00:00:00Z"),
            image("dangling", PROJECT, "2026-01-01T00:00:00Z"),
            image("foreign", PROJECT, "2026-01-01T00:00:00Z"),
            image("wrong-project", PROJECT, "2026-01-01T00:00:00Z"),
            image("owned", PROJECT, "2026-01-01T00:00:00Z"),
        ];
        let own = |tag: &str| format!("sakala/project-{PROJECT}:{tag}");
        let listed = vec![
            ListedImage {
                id: "retagged".to_owned(),
                references: vec![own("a"), "registry.example/app:latest".to_owned()],
            },
            ListedImage {
                id: "dangling".to_owned(),
                references: Vec::new(),
            },
            ListedImage {
                id: "foreign".to_owned(),
                references: vec!["sakala-imgfix/project:latest".to_owned()],
            },
            ListedImage {
                id: "wrong-project".to_owned(),
                references: vec![format!("sakala/project-{OTHER}:a")],
            },
            ListedImage {
                id: "owned".to_owned(),
                references: vec![own("a"), own("b")],
            },
        ];
        let everything = select_stale_images(
            &listed,
            &inspected,
            &usage(&[], &[]),
            at("2026-02-01T00:00:00Z"),
            RETENTION,
        );
        assert_eq!(chosen(&everything), ["owned"]);
        let project = select_project_images(
            &listed,
            &inspected,
            &usage(&[], &[]),
            Uuid::parse_str(PROJECT).expect("uuid"),
        );
        assert_eq!(chosen(&project), ["owned"]);
        assert_eq!(project[0].references, [own("a"), own("b")]);
    }

    #[test]
    fn removing_a_project_takes_all_its_images_but_those_a_container_uses() {
        let inspected = [
            image("fresh", PROJECT, "2026-01-31T23:59:00Z"),
            image("old", PROJECT, "2026-01-01T00:00:00Z"),
            image("held", PROJECT, "2026-01-01T00:00:00Z"),
            image("other", OTHER, "2026-01-01T00:00:00Z"),
        ];
        let stale = select_project_images(
            &listed(&inspected),
            &inspected,
            &usage(&["held"], &[]),
            Uuid::parse_str(PROJECT).expect("uuid"),
        );
        assert_eq!(chosen(&stale), ["fresh", "old"]);
    }

    fn project(id: &str) -> Uuid {
        Uuid::parse_str(id).expect("uuid")
    }

    /// Adds `sakala/project-<project>:previous` to the names of `id`.
    fn tag_previous(listed: &mut [ListedImage], id: &str, project_id: &str) {
        listed
            .iter_mut()
            .find(|image| image.id == id)
            .expect("listed image")
            .references
            .push(previous_image_reference(project(project_id)));
    }

    /// Deployments I1 to I4, each built a day after the one before.
    fn four_deployments() -> [InspectedImage; 4] {
        [
            image("i1", PROJECT, "2026-01-01T00:00:00Z"),
            image("i2", PROJECT, "2026-01-02T00:00:00Z"),
            image("i3", PROJECT, "2026-01-03T00:00:00Z"),
            image("i4", PROJECT, "2026-01-04T00:00:00Z"),
        ]
    }

    fn keep_rule(
        listed: &[ListedImage],
        inspected: &[InspectedImage],
        in_use: &[&str],
    ) -> Vec<String> {
        select_stale_images(
            listed,
            inspected,
            &usage(in_use, &[PROJECT]),
            at("2026-01-04T00:00:01Z"),
            RETENTION,
        )
        .into_iter()
        .map(|image| image.id)
        .collect()
    }

    #[test]
    fn the_tagged_previous_image_is_kept_instead_of_the_newest_older_one() {
        let inspected = four_deployments();
        let mut listed = listed(&inspected);
        // I4 runs after a rollback from I3 to I2... and back to I4; I2 is previous.
        tag_previous(&mut listed, "i2", PROJECT);
        assert_eq!(keep_rule(&listed, &inspected, &["i4"]), ["i3", "i1"]);
    }

    #[test]
    fn without_the_tag_the_newest_image_older_than_the_live_one_is_previous() {
        let inspected = four_deployments();
        let listed = listed(&inspected);
        // A failed deployment's I4 is newer than the live I3 and goes too.
        assert_eq!(keep_rule(&listed, &inspected, &["i3"]), ["i4", "i1"]);
    }

    #[test]
    fn every_image_a_container_uses_is_kept_in_any_state_and_for_every_replica() {
        let inspected = four_deployments();
        let mut listed = listed(&inspected);
        tag_previous(&mut listed, "i1", PROJECT);
        // Two replicas of I4 running, and a sleeping (stopped) container of I2
        // that `docker ps --all` still lists.
        let usage = parse_container_usage(&lines(&[
            serde_json::json!({"image": "i4", "project_id": PROJECT}),
            serde_json::json!({"image": "i4", "project_id": PROJECT}),
            serde_json::json!({"image": "i2", "project_id": PROJECT}),
        ]));
        let stale = select_stale_images(
            &listed,
            &inspected,
            &usage,
            at("2026-01-04T00:00:01Z"),
            RETENTION,
        );
        assert_eq!(chosen(&stale), ["i3"]);
    }

    #[test]
    fn a_previous_tag_outside_the_project_or_on_a_foreign_image_is_never_followed() {
        let inspected = four_deployments();
        let mut listed = listed(&inspected);
        // Someone tagged I1 as OTHER's previous: not PROJECT's previous, and
        // not PROJECT's to remove either.
        tag_previous(&mut listed, "i1", OTHER);
        // I2 carries PROJECT's previous tag but also a foreign name.
        tag_previous(&mut listed, "i2", PROJECT);
        listed[1]
            .references
            .push("registry.example/app:latest".to_owned());
        assert_eq!(keep_rule(&listed, &inspected, &["i4"]), ["i3"]);
    }

    #[test]
    fn an_orphaned_project_loses_its_previous_image_past_the_grace_with_that_tag_first() {
        let inspected = four_deployments();
        let mut listed = listed(&inspected);
        tag_previous(&mut listed, "i3", PROJECT);
        let stale = select_stale_images(
            &listed,
            &inspected,
            &usage(&[], &[]),
            at("2026-02-01T00:00:00Z"),
            RETENTION,
        );
        assert_eq!(chosen(&stale), ["i4", "i3", "i2", "i1"]);
        assert_eq!(
            stale[1].references,
            [
                previous_image_reference(project(PROJECT)),
                format!("sakala/project-{PROJECT}:i3"),
            ]
        );
    }

    fn container(name: &str, image: &str, running: bool, created: &str) -> ProjectContainer {
        ProjectContainer {
            name: name.to_owned(),
            image: image.to_owned(),
            running,
            created: at(created),
            one_off: false,
        }
    }

    fn current(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn reads_every_container_of_a_project() {
        let containers = parse_project_containers(&lines(&[
            serde_json::json!({
                "name": "/sakala-app-11111111-a",
                "image": "sha256:a",
                "running": true,
                "created": "2026-11-23T01:02:03.456789Z",
            }),
            serde_json::json!({
                "name": "/sakala-app-11111111-b",
                "image": "sha256:b",
                "running": false,
                "created": "2026-11-23T08:02:03+07:00",
            }),
        ]))
        .expect("containers");
        assert_eq!(
            containers,
            [
                container(
                    "sakala-app-11111111-a",
                    "sha256:a",
                    true,
                    "2026-11-23T01:02:03.456789Z"
                ),
                container(
                    "sakala-app-11111111-b",
                    "sha256:b",
                    false,
                    "2026-11-23T01:02:03Z"
                ),
            ]
        );
        assert!(
            parse_project_containers(r#"{"name":"/a","image":"sha256:a","running":true}"#).is_err()
        );
        assert!(parse_project_containers("/a\tsha256:a\ttrue\t2026-11-23T01:02:03Z\n").is_err());
    }

    #[test]
    fn tells_a_one_off_container_from_a_workload() {
        let containers = parse_project_containers(&lines(&[
            serde_json::json!({
                "name": "/sakala-app-11111111-a",
                "image": "sha256:a",
                "running": true,
                "created": "2026-11-23T01:02:03Z",
                "role": "",
            }),
            serde_json::json!({
                "name": "/sakala-job-11111111-b",
                "image": "sha256:a",
                "running": true,
                "created": "2026-11-23T01:02:04Z",
                "role": "job",
            }),
        ]))
        .expect("containers");
        assert!(!containers[0].one_off);
        assert!(containers[1].one_off);
    }

    #[test]
    fn a_deployment_marks_the_image_of_the_workload_it_replaced() {
        let containers = [
            container("new-0", "i5", true, "2026-01-05T00:00:00Z"),
            container("new-1", "i5", true, "2026-01-05T00:00:01Z"),
            container("old-0", "i4", true, "2026-01-04T00:00:00Z"),
            container("old-1", "i4", true, "2026-01-04T00:00:01Z"),
        ];
        assert_eq!(
            replaced_image(&containers, &current(&["new-0", "new-1"])),
            Some("i4".to_owned())
        );
    }

    #[test]
    fn a_redeploy_that_reuses_the_live_image_does_not_move_previous() {
        let containers = [
            container("new", "i4", true, "2026-01-05T00:00:00Z"),
            container("old", "i4", true, "2026-01-04T00:00:00Z"),
        ];
        assert_eq!(replaced_image(&containers, &current(&["new"])), None);
    }

    #[test]
    fn a_rollback_from_i5_to_i3_makes_i5_previous() {
        let containers = [
            container("rollback", "i3", true, "2026-01-06T00:00:00Z"),
            container("live", "i5", true, "2026-01-05T00:00:00Z"),
        ];
        assert_eq!(
            replaced_image(&containers, &current(&["rollback"])),
            Some("i5".to_owned())
        );
    }

    fn files<'a>(live: Option<&'a str>, replaced: Option<&'a str>) -> FilesImages<'a> {
        FilesImages { live, replaced }
    }

    #[test]
    fn moving_from_a_container_to_files_marks_the_containers_image() {
        let containers = [container("old", "i4", true, "2026-01-04T00:00:00Z")];
        assert_eq!(
            replaced_image_with_files(&containers, &[], files(Some("i5"), None)),
            Some("i4".to_owned())
        );
        // Files from the very image the container ran: previous stays.
        assert_eq!(
            replaced_image_with_files(&containers, &[], files(Some("i4"), None)),
            None
        );
    }

    #[test]
    fn files_replacing_files_marks_the_replaced_routes_image() {
        assert_eq!(
            replaced_image_with_files(&[], &[], files(Some("i5"), Some("i4"))),
            Some("i4".to_owned())
        );
        assert_eq!(
            replaced_image_with_files(&[], &[], files(Some("i4"), Some("i4"))),
            None
        );
        assert_eq!(
            replaced_image_with_files(&[], &[], files(Some("i1"), None)),
            None
        );
    }

    #[test]
    fn the_replaced_routes_image_wins_over_a_container_a_failed_cleanup_left() {
        let containers = [container("stale", "i3", true, "2026-01-03T00:00:00Z")];
        assert_eq!(
            replaced_image_with_files(&containers, &[], files(Some("i5"), Some("i4"))),
            Some("i4".to_owned())
        );
    }

    #[test]
    fn moving_from_files_to_a_container_marks_the_routes_image() {
        let containers = [container("new", "i5", true, "2026-01-05T00:00:00Z")];
        assert_eq!(
            replaced_image_with_files(&containers, &current(&["new"]), files(None, Some("i4"))),
            Some("i4".to_owned())
        );
        // A container of the same image the files came from: previous stays.
        let containers = [container("new", "i4", true, "2026-01-05T00:00:00Z")];
        assert_eq!(
            replaced_image_with_files(&containers, &current(&["new"]), files(None, Some("i4"))),
            None
        );
    }

    #[test]
    fn a_project_served_as_files_keeps_its_live_and_previous_images() {
        let inspected = four_deployments();
        let mut listed = listed(&inspected);
        tag_previous(&mut listed, "i3", PROJECT);
        // No container at all, long past the grace for a project without one.
        let mut held = usage(&[], &[]);
        let later = at("2026-06-01T00:00:00Z");
        assert_eq!(
            chosen(&select_stale_images(
                &listed, &inspected, &held, later, RETENTION
            )),
            ["i4", "i3", "i2", "i1"]
        );
        held.add_served([ServedImage {
            project_id: project(PROJECT),
            image_id: "i4".to_owned(),
        }]);
        assert_eq!(
            chosen(&select_stale_images(
                &listed, &inspected, &held, later, RETENTION
            )),
            ["i2", "i1"]
        );
        // Removing a project's images never takes what a route still serves.
        assert_eq!(
            chosen(&select_project_images(
                &listed,
                &inspected,
                &held,
                project(PROJECT)
            )),
            ["i1", "i2", "i3"]
        );
    }

    #[test]
    fn a_first_deployment_replaces_nothing() {
        let containers = [container("first", "i1", true, "2026-01-01T00:00:00Z")];
        assert_eq!(replaced_image(&containers, &current(&["first"])), None);
    }

    #[test]
    fn the_running_workload_is_the_replaced_one_even_beside_a_newer_stopped_container() {
        let containers = [
            container("new", "i5", true, "2026-01-05T00:00:00Z"),
            container("serving", "i3", true, "2026-01-03T00:00:00Z"),
            container("left-behind", "i4", false, "2026-01-04T00:00:00Z"),
        ];
        assert_eq!(
            replaced_image(&containers, &current(&["new"])),
            Some("i3".to_owned())
        );
    }

    #[test]
    fn a_deployment_of_a_sleeping_project_replaces_its_stopped_workload() {
        let containers = [
            container("new", "i5", true, "2026-01-05T00:00:00Z"),
            container("asleep", "i4", false, "2026-01-04T00:00:00Z"),
            container("older", "i3", false, "2026-01-03T00:00:00Z"),
        ];
        assert_eq!(
            replaced_image(&containers, &current(&["new"])),
            Some("i4".to_owned())
        );
    }

    /// The whole post-deployment decision: deploy A, B, C, then roll back to B.
    #[test]
    fn deploying_a_b_c_keeps_c_and_b_and_a_rollback_to_b_keeps_b_and_c() {
        let inspected = [
            image("a", PROJECT, "2026-01-01T00:00:00Z"),
            image("b", PROJECT, "2026-01-02T00:00:00Z"),
            image("c", PROJECT, "2026-01-03T00:00:00Z"),
        ];
        let mut listed = listed(&inspected);

        // C goes live over B.
        let after_c = [
            container("c", "c", true, "2026-01-03T00:00:00Z"),
            container("b", "b", true, "2026-01-02T00:00:00Z"),
        ];
        let previous = replaced_image(&after_c, &current(&["c"])).expect("b is replaced");
        assert_eq!(previous, "b");
        tag_previous(&mut listed, &previous, PROJECT);
        // B's container is removed before the prune.
        assert_eq!(keep_rule(&listed, &inspected, &["c"]), ["a"]);

        // Roll back to B, reusing its image, over C. A is gone by now.
        let inspected = [inspected[1].clone(), inspected[2].clone()];
        let mut listed = self::listed(&inspected);
        tag_previous(&mut listed, "b", PROJECT);
        let after_rollback = [
            container("rollback", "b", true, "2026-01-04T00:00:00Z"),
            container("c", "c", true, "2026-01-03T00:00:00Z"),
        ];
        let previous =
            replaced_image(&after_rollback, &current(&["rollback"])).expect("c is replaced");
        assert_eq!(previous, "c");
        // Moving the tag leaves B with its own name only.
        listed[0].references.pop();
        tag_previous(&mut listed, "c", PROJECT);
        assert!(keep_rule(&listed, &inspected, &["b"]).is_empty());
    }

    fn unlabelled(id: &str, created: &str) -> InspectedImage {
        InspectedImage {
            unlabelled: true,
            ..image(id, "<no value>", created)
        }
    }

    fn named(id: &str, references: &[&str]) -> ListedImage {
        ListedImage {
            id: id.to_owned(),
            references: references.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    #[test]
    fn reads_whether_an_image_has_a_project_label_at_all() {
        let created = "2026-01-01T00:00:00Z";
        let inspected = parse_image_inspect(&lines(&[
            inspect_row("sha256:a", created, 1, serde_json::json!({"Labels": null})),
            inspect_row(
                "sha256:b",
                created,
                1,
                serde_json::json!({"Labels": {"dev.sakala.managed": "true"}}),
            ),
            inspect_row(
                "sha256:c",
                created,
                1,
                serde_json::json!({"Labels": {"dev.sakala.project-id": "not-a-uuid"}}),
            ),
            inspect_row(
                "sha256:d",
                created,
                1,
                serde_json::json!({"Labels": {"dev.sakala.project-id": PROJECT}}),
            ),
        ]))
        .expect("inspect output");
        let unlabelled = inspected
            .iter()
            .map(|image| image.unlabelled)
            .collect::<Vec<_>>();
        assert_eq!(unlabelled, [true, true, false, false]);
    }

    #[test]
    fn only_names_all_in_one_project_repository_name_a_project() {
        let project = Uuid::parse_str(PROJECT).expect("uuid");
        let own = format!("sakala/project-{PROJECT}:0123456789ab-22222222");
        let previous = format!("sakala/project-{PROJECT}:previous");
        assert_eq!(
            repository_project(&[own.clone(), previous.clone()]),
            Some(project)
        );
        for references in [
            vec![],
            vec![own.clone(), "nginx:latest".to_owned()],
            vec![own.clone(), format!("sakala/project-{OTHER}:t")],
            vec![format!("sakala/project-{PROJECT}:")],
            vec![format!("sakala/project-{PROJECT}")],
            vec!["sakala/project-FF66ED4A-6303-4BE6-8EF4-63C28B112680:t".to_owned()],
            vec![format!("sakala/project-{}:t", PROJECT.replace('-', ""))],
            vec!["sakala/project-not-a-uuid:t".to_owned()],
            vec![format!("registry.example/sakala/project-{PROJECT}:t")],
            vec![format!("sakala/project-{PROJECT}-x:t")],
        ] {
            assert_eq!(repository_project(&references), None, "{references:?}");
        }
    }

    #[test]
    fn unlabelled_images_named_in_a_project_repository_join_the_listing() {
        let labelled = vec![named("labelled", &[&format!("sakala/project-{PROJECT}:a")])];
        let all = vec![
            named("labelled", &[&format!("sakala/project-{PROJECT}:a")]),
            named("legacy", &[&format!("sakala/project-{PROJECT}:b")]),
            named("other", &[&format!("sakala/project-{OTHER}:c")]),
            named(
                "mixed",
                &[&format!("sakala/project-{PROJECT}:d"), "nginx:latest"],
            ),
            named("foreign", &["caddy:2.11.3-alpine"]),
            named("dangling", &[]),
        ];
        let ids = |listed: &[ListedImage]| {
            listed
                .iter()
                .map(|image| image.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&with_named_images(labelled.clone(), all.clone(), None)),
            ["labelled", "legacy", "other", "mixed"]
        );
        let project = Uuid::parse_str(PROJECT).expect("uuid");
        let scoped = with_named_images(labelled, all, Some(project));
        assert_eq!(ids(&scoped), ["labelled", "legacy", "mixed"]);
        assert_eq!(
            scoped[2].references,
            [
                format!("sakala/project-{PROJECT}:d"),
                "nginx:latest".to_owned()
            ],
            "every name is kept, so ownership is decided on all of them"
        );
    }

    #[test]
    fn only_an_image_without_any_project_label_is_adopted_by_its_names() {
        let listed = vec![
            named("legacy", &[&format!("sakala/project-{PROJECT}:a")]),
            named(
                "mixed",
                &[&format!("sakala/project-{PROJECT}:b"), "nginx:latest"],
            ),
            named("invalid-label", &[&format!("sakala/project-{PROJECT}:c")]),
            named("other-label", &[&format!("sakala/project-{PROJECT}:d")]),
        ];
        let mut inspected = vec![
            unlabelled("legacy", "2026-01-01T00:00:00Z"),
            unlabelled("mixed", "2026-01-01T00:00:00Z"),
            image("invalid-label", "not-a-uuid", "2026-01-01T00:00:00Z"),
            image("other-label", OTHER, "2026-01-01T00:00:00Z"),
        ];
        adopt_unlabelled_images(&listed, &mut inspected);
        let projects = inspected
            .iter()
            .map(|image| image.project_id)
            .collect::<Vec<_>>();
        let project = Uuid::parse_str(PROJECT).expect("uuid");
        let other = Uuid::parse_str(OTHER).expect("uuid");
        assert_eq!(projects, [Some(project), None, None, Some(other)]);
    }

    /// Railpack images of an earlier Agent: no labels, a live one, a previous
    /// one, an older one, and the images of a project that is gone.
    #[test]
    fn adopted_images_follow_the_same_keep_rules() {
        let inspected_before = [
            unlabelled("old", "2026-01-01T00:00:00Z"),
            unlabelled("previous", "2026-01-02T00:00:00Z"),
            unlabelled("live", "2026-01-03T00:00:00Z"),
            unlabelled("stopped", "2026-01-04T00:00:00Z"),
            unlabelled("gone", "2026-01-01T00:00:00Z"),
            unlabelled("shared", "2026-01-01T00:00:00Z"),
        ];
        let listed = vec![
            named("old", &[&format!("sakala/project-{PROJECT}:old")]),
            named(
                "previous",
                &[&format!("sakala/project-{PROJECT}:previous-one")],
            ),
            named("live", &[&format!("sakala/project-{PROJECT}:live")]),
            named("stopped", &[&format!("sakala/project-{PROJECT}:stopped")]),
            named("gone", &[&format!("sakala/project-{OTHER}:gone")]),
            named(
                "shared",
                &[&format!("sakala/project-{OTHER}:x"), "nginx:latest"],
            ),
        ];
        let mut inspected = inspected_before.to_vec();
        adopt_unlabelled_images(&listed, &mut inspected);
        // A sleeping replica keeps its image as much as a running one does.
        let usage = usage(&["live", "stopped"], &[PROJECT]);
        let stale = select_stale_images(
            &listed,
            &inspected,
            &usage,
            at("2026-02-01T00:00:00Z"),
            RETENTION,
        );
        assert_eq!(chosen(&stale), ["old", "gone"]);
        assert_eq!(
            stale[1].references,
            [format!("sakala/project-{OTHER}:gone")]
        );
    }
}
