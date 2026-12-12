//! Static sites served without a container.
//!
//! A deployment whose image is one of Railpack's two static-file images (a
//! folder of files, or a JavaScript single-page app) can be served by the
//! node's router straight from a folder: the Agent copies the files out of the
//! image it built and writes a route that serves them, and no container of
//! the deployment runs. The image stays the deployment's artefact, so image
//! reuse and rollback work as before. Sent only to a node that advertises
//! [`STATIC_FILES_CAPABILITY`]; the Agent decides from the built image, and
//! falls back to a container whenever the image is anything else.

use serde::{Deserialize, Serialize};

/// Capability of a node that reads `DeployProject.static_files` and reports
/// `serving` in the deployment result. Advertised only when the operator set
/// `SAKALA_STATIC_FILES_DIR` and the router can read that folder.
pub const STATIC_FILES_CAPABILITY: &str = "static-files";

/// Event of a deployment that serves its files from the router. Its metadata
/// names the image, the file count, and the bytes copied.
pub const STATIC_FILES_SERVED_EVENT: &str = "deployment.static_files.served";

/// Event of a deployment that was asked to serve its files without a
/// container but runs one instead. Its metadata names one
/// [`StaticFilesFallbackReason`]; none of them fails the deployment.
pub const STATIC_FILES_SKIPPED_EVENT: &str = "deployment.static_files.skipped";

/// How a deployment that went live serves its domain.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServingMode {
    /// Containers behind the router, as every deployment before static files.
    Container,
    /// The router serves files the Agent copied out of the image. No container
    /// of the deployment runs, so it never sleeps.
    Files,
}

/// Why a deployment asked to serve its files runs as a container instead.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaticFilesFallbackReason {
    /// The image was not built by Railpack.
    BuilderNotRailpack,
    /// The deployment has a start command, a release command, worker
    /// processes, or a `BASH_ENV`, `ENV`, or `PATH` variable that would change
    /// what the image's shell runs, which only a container honours.
    CustomCommands,
    /// The image's command or working directory is not one of Railpack's two
    /// Caddy commands.
    ImageCommand,
    /// The image's Caddyfile is not Railpack's template, for example because
    /// the repository brings its own.
    CaddyfileChanged,
    /// The folder the Caddyfile serves is outside the image's `/app`.
    RootOutsideApp,
    /// The folder holds a symlink, a hard link, a device, or another entry
    /// that is not a plain file or directory.
    UnsupportedEntry,
    /// The files add up to more than the node allows per site.
    TooLarge,
    /// The folder holds more files and directories than the node allows.
    TooManyEntries,
    /// The image could not be read or the files could not be copied.
    CopyFailed,
}

impl StaticFilesFallbackReason {
    /// The wire name, the same one serde writes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BuilderNotRailpack => "builder_not_railpack",
            Self::CustomCommands => "custom_commands",
            Self::ImageCommand => "image_command",
            Self::CaddyfileChanged => "caddyfile_changed",
            Self::RootOutsideApp => "root_outside_app",
            Self::UnsupportedEntry => "unsupported_entry",
            Self::TooLarge => "too_large",
            Self::TooManyEntries => "too_many_entries",
            Self::CopyFailed => "copy_failed",
        }
    }
}

/// Error codes of commands that meet a project served as files.
pub mod error_codes {
    /// `SleepProject` for a project whose route serves files: nothing runs, so
    /// there is nothing to stop. The route stays as it is.
    pub const STATIC_FILES_NEVER_SLEEP: &str = "static_files_never_sleep";
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn serving_modes_use_their_wire_names() {
        assert_eq!(
            serde_json::to_value(ServingMode::Container).expect("serialize"),
            json!("container")
        );
        assert_eq!(
            serde_json::to_value(ServingMode::Files).expect("serialize"),
            json!("files")
        );
    }

    #[test]
    fn fallback_reasons_use_the_names_serde_writes() {
        for reason in [
            StaticFilesFallbackReason::BuilderNotRailpack,
            StaticFilesFallbackReason::CustomCommands,
            StaticFilesFallbackReason::ImageCommand,
            StaticFilesFallbackReason::CaddyfileChanged,
            StaticFilesFallbackReason::RootOutsideApp,
            StaticFilesFallbackReason::UnsupportedEntry,
            StaticFilesFallbackReason::TooLarge,
            StaticFilesFallbackReason::TooManyEntries,
            StaticFilesFallbackReason::CopyFailed,
        ] {
            assert_eq!(
                serde_json::to_value(reason).expect("serialize"),
                json!(reason.as_str())
            );
        }
    }
}
