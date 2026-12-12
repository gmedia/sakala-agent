//! Decides, from an image Railpack built, whether the router can serve its
//! files instead of a container, and what it then serves.
//!
//! Railpack serves static sites with Caddy in two ways, and both are
//! recognised only when the image is exactly what Railpack writes:
//!
//! - a folder of files (`Staticfile`, `public/`, an `index.html` at the root,
//!   or `RAILPACK_STATIC_FILE_ROOT`), started with
//!   `caddy run --config Caddyfile ...` from `/app`;
//! - a JavaScript single-page app (Vite, Astro SPA, CRA, Angular, React Router,
//!   or `RAILPACK_SPA_OUTPUT_DIR`), started with `caddy run --config /Caddyfile ...`.
//!
//! The image's Caddyfile must then equal Railpack's template once its root and
//! index fallback are filled in, compared line by line with whitespace
//! collapsed (Railpack runs `caddy fmt` over it). A repository that brings its
//! own `Caddyfile` or `Caddyfile.template` therefore keeps its container.
//!
//! The two templates below are copied verbatim from
//! <https://github.com/railwayapp/railpack> at tag `v0.23.0` (commit
//! `ffdb0331677897577eafe61edc600aafdec387be`):
//! `core/providers/node/Caddyfile.template` and
//! `core/providers/staticfile/Caddyfile.template`. The image command and the
//! working directory come from `buildkit/convert.go`, `core/providers/node/spa.go`,
//! and `core/providers/staticfile/staticfile.go` of the same tag. A Railpack
//! upgrade that changes any of them makes every static site fall back to a
//! container until these are updated; the tests pin both.

use sakala_agent_protocol::StaticFilesFallbackReason;
use serde::Deserialize;

/// The Railpack release the templates come from. Kept in step with the
/// frontend Sakala pins (`SAKALA_RAILPACK_FRONTEND`).
pub const RAILPACK_TEMPLATES_VERSION: &str = "v0.23.0";

/// `core/providers/node/Caddyfile.template`, for a single-page app.
pub(crate) const SPA_TEMPLATE: &str = include_str!("railpack-v0.23.0/node.Caddyfile.template");
/// `core/providers/staticfile/Caddyfile.template`, for a folder of files.
pub(crate) const STATICFILE_TEMPLATE: &str =
    include_str!("railpack-v0.23.0/staticfile.Caddyfile.template");

/// The working directory of every Railpack image (`buildkit/convert.go`).
pub(crate) const RAILPACK_APP_DIR: &str = "/app";
/// The entrypoint of every Railpack image; the start command is its argument.
const RAILPACK_ENTRYPOINT: [&str; 2] = ["/bin/bash", "-c"];
/// The start command of a single-page app (`spa.go`).
const SPA_COMMAND: &str = "caddy run --config /Caddyfile --adapter caddyfile 2>&1";
/// The start command of a folder of files (`staticfile.go`), relative to `/app`.
const STATICFILE_COMMAND: &str = "caddy run --config Caddyfile --adapter caddyfile 2>&1";
/// Where each kind keeps its Caddyfile in the image.
const SPA_CADDYFILE: &str = "/Caddyfile";
const STATICFILE_CADDYFILE: &str = "/app/Caddyfile";

/// The template values Railpack fills in.
const SPA_ROOT_PLACEHOLDER: &str = "{{.DIST_DIR}}";
const STATICFILE_ROOT_PLACEHOLDER: &str = "{{.StaticFileRoot}}";
const INDEX_FALLBACK_OPEN: &str = "{{if .IndexFallback}}";
const INDEX_FALLBACK_CLOSE: &str = "{{end}}";
/// The `root` directive of both templates, after whitespace is collapsed.
const ROOT_DIRECTIVE: &str = "root * ";
const PATH_SEPARATOR: char = '/';
const CURRENT_DIRECTORY: &str = ".";
const PARENT_DIRECTORY: &str = "..";

/// Which of Railpack's two Caddy images an image is, by its command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RailpackCaddyImage {
    SinglePageApp,
    StaticFiles,
}

impl RailpackCaddyImage {
    /// The Caddyfile the image starts Caddy with.
    pub(crate) const fn caddyfile_path(self) -> &'static str {
        match self {
            Self::SinglePageApp => SPA_CADDYFILE,
            Self::StaticFiles => STATICFILE_CADDYFILE,
        }
    }
}

/// What the router serves for a site, as Railpack's template of its kind does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SiteKind {
    /// The single-page app template: every unknown path falls back to
    /// `/index.html`, and only `nosniff` is added.
    SinglePageApp,
    /// The folder-of-files template: Railpack's security headers, error pages
    /// at `/{status}.html`, and the `/index.html` fallback only when the
    /// `Staticfile` asks for it.
    StaticFiles { index_fallback: bool },
}

/// One response header of a template, as the route writes it: the name, then
/// the value exactly as the template quotes it.
pub type TemplateHeader = (&'static str, &'static str);

/// The headers both templates set.
const COMMON_HEADERS: [TemplateHeader; 1] = [("X-Content-Type-Options", "\"nosniff\"")];
/// The headers only the folder-of-files template adds.
const STATICFILE_HEADERS: [TemplateHeader; 3] = [
    ("X-XSS-Protection", "\"1; mode=block\""),
    ("Referrer-Policy", "\"strict-origin-when-cross-origin\""),
    (
        "Content-Security-Policy",
        "\"default-src 'self'; img-src 'self' data: https: *; style-src 'self' 'unsafe-inline' https: *; script-src 'self' 'unsafe-inline' https: *; font-src 'self' data: https: *; connect-src 'self' https: *; media-src 'self' https: *; object-src 'none'; frame-src 'self' https: *;\"",
    ),
];

impl SiteKind {
    /// Whether an unknown path is answered with `/index.html`.
    #[must_use]
    pub const fn index_fallback(self) -> bool {
        match self {
            Self::SinglePageApp => true,
            Self::StaticFiles { index_fallback } => index_fallback,
        }
    }

    /// Whether an error is answered with `/{status}.html` when the site has one.
    #[must_use]
    pub const fn error_pages(self) -> bool {
        matches!(self, Self::StaticFiles { .. })
    }

    /// The response headers the template sets, in its order.
    #[must_use]
    pub fn headers(self) -> Vec<TemplateHeader> {
        let mut headers = Vec::new();
        if matches!(self, Self::StaticFiles { .. }) {
            headers.extend(STATICFILE_HEADERS);
        }
        headers.extend(COMMON_HEADERS);
        headers
    }
}

/// A site the router can serve: what kind it is, and the folder of the image
/// that holds its files, absolute and under [`RAILPACK_APP_DIR`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StaticSite {
    pub kind: SiteKind,
    pub root: String,
}

/// The part of `docker image inspect --format '{{json .Config}}'` that says
/// how an image starts.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub(crate) struct ImageConfig {
    #[serde(rename = "Entrypoint", default)]
    entrypoint: Option<Vec<String>>,
    #[serde(rename = "Cmd", default)]
    cmd: Option<Vec<String>>,
    #[serde(rename = "WorkingDir", default)]
    working_dir: Option<String>,
}

impl ImageConfig {
    pub(crate) fn parse(stdout: &str) -> Option<Self> {
        serde_json::from_str(stdout.trim()).ok()
    }

    /// Which Railpack Caddy image this is, or `None` for any other command or
    /// working directory.
    pub(crate) fn railpack_caddy_image(&self) -> Option<RailpackCaddyImage> {
        let entrypoint = self.entrypoint.as_deref().unwrap_or_default();
        if entrypoint != RAILPACK_ENTRYPOINT
            || self.working_dir.as_deref() != Some(RAILPACK_APP_DIR)
        {
            return None;
        }
        match self.cmd.as_deref().unwrap_or_default() {
            [command] if command == SPA_COMMAND => Some(RailpackCaddyImage::SinglePageApp),
            [command] if command == STATICFILE_COMMAND => Some(RailpackCaddyImage::StaticFiles),
            _ => None,
        }
    }
}

/// Reads the image's Caddyfile against Railpack's template of its kind and
/// returns the site it describes.
pub(crate) fn classify_caddyfile(
    image: RailpackCaddyImage,
    caddyfile: &str,
) -> Result<StaticSite, StaticFilesFallbackReason> {
    let normalized = normalize(caddyfile);
    let mut roots = normalized
        .iter()
        .filter_map(|line| line.strip_prefix(ROOT_DIRECTIVE));
    let (Some(root), None) = (roots.next(), roots.next()) else {
        return Err(StaticFilesFallbackReason::CaddyfileChanged);
    };
    if root.is_empty() || !root.chars().all(is_root_char) {
        return Err(StaticFilesFallbackReason::CaddyfileChanged);
    }
    let kind = match image {
        RailpackCaddyImage::SinglePageApp => {
            (normalize(&SPA_TEMPLATE.replace(SPA_ROOT_PLACEHOLDER, root)) == normalized)
                .then_some(SiteKind::SinglePageApp)
        }
        RailpackCaddyImage::StaticFiles => [false, true].into_iter().find_map(|index_fallback| {
            (normalize(&staticfile_caddyfile(root, index_fallback)) == normalized)
                .then_some(SiteKind::StaticFiles { index_fallback })
        }),
    }
    .ok_or(StaticFilesFallbackReason::CaddyfileChanged)?;
    let root = resolve_root(root).ok_or(StaticFilesFallbackReason::RootOutsideApp)?;
    Ok(StaticSite { kind, root })
}

/// The folder-of-files template as Railpack renders it: the root filled in,
/// and each `{{if .IndexFallback}}...{{end}}` kept or dropped.
fn staticfile_caddyfile(root: &str, index_fallback: bool) -> String {
    let mut rendered = String::new();
    let mut rest = STATICFILE_TEMPLATE.replace(STATICFILE_ROOT_PLACEHOLDER, root);
    while let Some(start) = rest.find(INDEX_FALLBACK_OPEN) {
        let Some(length) = rest[start..].find(INDEX_FALLBACK_CLOSE) else {
            break;
        };
        rendered.push_str(&rest[..start]);
        if index_fallback {
            rendered.push_str(&rest[start + INDEX_FALLBACK_OPEN.len()..start + length]);
        }
        rest = rest[start + length + INDEX_FALLBACK_CLOSE.len()..].to_owned();
    }
    rendered.push_str(&rest);
    rendered
}

/// Every non-blank line, trimmed, with each run of whitespace as one space.
fn normalize(caddyfile: &str) -> Vec<String> {
    caddyfile
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect()
}

/// A root is one plain path token: no quote, brace, placeholder, comment, or
/// anything else Caddy would read as more than a path.
fn is_root_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | '/' | '@' | '+')
}

/// The root as an absolute path under `/app`, relative ones taken from `/app`
/// as Caddy does there. `None` when it leaves `/app` or climbs with `..`.
fn resolve_root(root: &str) -> Option<String> {
    let app = RAILPACK_APP_DIR.trim_start_matches(PATH_SEPARATOR);
    let mut components = root
        .split(PATH_SEPARATOR)
        .filter(|component| !component.is_empty() && *component != CURRENT_DIRECTORY)
        .collect::<Vec<_>>();
    if components.contains(&PARENT_DIRECTORY) {
        return None;
    }
    if root.starts_with(PATH_SEPARATOR) {
        if components.first() != Some(&app) {
            return None;
        }
    } else {
        components.insert(0, app);
    }
    Some(format!("{PATH_SEPARATOR}{}", components.join("/")))
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::*;

    fn hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Any edit to the embedded templates, or a copy from another Railpack
    /// release, fails here. The digests are of the files at tag v0.23.0.
    #[test]
    fn the_templates_are_the_upstream_files_of_the_pinned_release() {
        assert_eq!(
            hex(SPA_TEMPLATE.as_bytes()),
            "29ba4d9d702455dbc4aa59bb6eb53e6e415133068cf109882017e6a3ec2aae9d"
        );
        assert_eq!(
            hex(STATICFILE_TEMPLATE.as_bytes()),
            "a7acd519bc8ed97bed2b858de2b0f9eb5b9927b2a72a75bb201308365032bcb4"
        );
    }

    /// A Railpack upgrade must come with templates of the new release.
    #[test]
    fn the_default_railpack_frontend_is_the_release_of_the_templates() {
        assert!(
            crate::DockerRuntimeConfig::default()
                .railpack_frontend
                .ends_with(&format!(":{RAILPACK_TEMPLATES_VERSION}"))
        );
    }

    fn spa(root: &str) -> String {
        SPA_TEMPLATE.replace(SPA_ROOT_PLACEHOLDER, root)
    }

    fn config(entrypoint: &[&str], cmd: &[&str], working_dir: &str) -> ImageConfig {
        ImageConfig {
            entrypoint: Some(entrypoint.iter().map(|part| (*part).to_owned()).collect()),
            cmd: Some(cmd.iter().map(|part| (*part).to_owned()).collect()),
            working_dir: Some(working_dir.to_owned()),
        }
    }

    #[test]
    fn only_railpacks_two_caddy_commands_from_app_are_recognised() {
        assert_eq!(
            config(&RAILPACK_ENTRYPOINT, &[SPA_COMMAND], "/app").railpack_caddy_image(),
            Some(RailpackCaddyImage::SinglePageApp)
        );
        assert_eq!(
            config(&RAILPACK_ENTRYPOINT, &[STATICFILE_COMMAND], "/app").railpack_caddy_image(),
            Some(RailpackCaddyImage::StaticFiles)
        );
        for other in [
            config(&RAILPACK_ENTRYPOINT, &[SPA_COMMAND], "/srv"),
            config(&["/bin/sh", "-c"], &[SPA_COMMAND], "/app"),
            config(&RAILPACK_ENTRYPOINT, &["node server.js"], "/app"),
            config(
                &RAILPACK_ENTRYPOINT,
                &["caddy run --config /Caddyfile --adapter caddyfile"],
                "/app",
            ),
            config(&RAILPACK_ENTRYPOINT, &[SPA_COMMAND, "--watch"], "/app"),
            config(&[], &["caddy", "run"], "/app"),
            ImageConfig::default(),
        ] {
            assert_eq!(other.railpack_caddy_image(), None, "{other:?}");
        }
    }

    #[test]
    fn reads_the_config_docker_prints() {
        let config = ImageConfig::parse(
            r#"{"Cmd":["caddy run --config Caddyfile --adapter caddyfile 2>&1"],"Entrypoint":["/bin/bash","-c"],"Env":["PATH=/bin"],"Labels":null,"WorkingDir":"/app"}"#,
        )
        .expect("config");
        assert_eq!(
            config.railpack_caddy_image(),
            Some(RailpackCaddyImage::StaticFiles)
        );
        assert_eq!(
            ImageConfig::parse(r#"{"Cmd":null,"Entrypoint":null}"#)
                .expect("config")
                .railpack_caddy_image(),
            None
        );
        assert!(ImageConfig::parse("<no value>").is_none());
    }

    #[test]
    fn a_single_page_app_serves_its_output_folder_with_the_fallback() {
        for (root, expected) in [
            ("/app/dist", "/app/dist"),
            ("/app/apps/web/dist", "/app/apps/web/dist"),
            ("/app/dist/browser", "/app/dist/browser"),
            ("/app", "/app"),
        ] {
            assert_eq!(
                classify_caddyfile(RailpackCaddyImage::SinglePageApp, &spa(root)),
                Ok(StaticSite {
                    kind: SiteKind::SinglePageApp,
                    root: expected.to_owned(),
                }),
                "{root}"
            );
        }
    }

    #[test]
    fn whitespace_from_caddy_fmt_does_not_matter() {
        let reformatted = spa("/app/dist")
            .replace('\t', "    ")
            .replace("\n\n", "\n\n\n")
            .replace("root * /app/dist", "root   *   /app/dist  ");
        assert_eq!(
            classify_caddyfile(RailpackCaddyImage::SinglePageApp, &reformatted)
                .map(|site| site.root),
            Ok("/app/dist".to_owned())
        );
    }

    #[test]
    fn a_folder_of_files_keeps_its_fallback_choice() {
        for (index_fallback, root, expected) in [
            (false, "public", "/app/public"),
            (true, "dist", "/app/dist"),
            (false, ".", "/app"),
            (false, "./site/", "/app/site"),
            (true, "/app/hello", "/app/hello"),
        ] {
            assert_eq!(
                classify_caddyfile(
                    RailpackCaddyImage::StaticFiles,
                    &staticfile_caddyfile(root, index_fallback)
                ),
                Ok(StaticSite {
                    kind: SiteKind::StaticFiles { index_fallback },
                    root: expected.to_owned(),
                }),
                "{root} {index_fallback}"
            );
        }
    }

    #[test]
    fn the_fallback_template_renders_as_railpack_does() {
        let without = staticfile_caddyfile("public", false);
        assert!(without.contains("\t# Try files with HTML extension\n"));
        assert!(without.contains("\ttry_files {path} {path}.html {path}/index.html\n"));
        let with = staticfile_caddyfile("public", true);
        assert!(with.contains("\t# Try files with HTML extension and handle SPA routing\n"));
        assert!(with.contains("\ttry_files {path} {path}.html {path}/index.html /index.html\n"));
        assert!(!with.contains("{{"));
        assert!(!without.contains("{{"));
    }

    #[test]
    fn any_change_to_the_template_keeps_the_container() {
        let site = spa("/app/dist");
        for changed in [
            site.replace("respond /health 200\n", ""),
            site.replace("hide .env*", "hide .env"),
            site.replace(
                "try_files {path} {path}.html {path}/index.html /index.html",
                "try_files {path} /index.html",
            ),
            format!("{site}\n:8080 {{\n\treverse_proxy api:3000\n}}\n"),
            site.replace("\tencode {", "\theader /api/* X-Api yes\n\tencode {"),
            site.replace("root * /app/dist", "root * /app/dist\n\troot * /app/other"),
            site.replace("root * /app/dist", "root * \"/app/dist\""),
            site.replace("root * /app/dist", "root * {env.ROOT}"),
            site.replace("root * /app/dist", "root * /app/my dist"),
            site.replace("root * /app/dist", "root /app/dist"),
            String::new(),
        ] {
            assert_eq!(
                classify_caddyfile(RailpackCaddyImage::SinglePageApp, &changed),
                Err(StaticFilesFallbackReason::CaddyfileChanged),
                "{changed}"
            );
        }
        // The folder template is not the app template, and the other way round.
        assert_eq!(
            classify_caddyfile(
                RailpackCaddyImage::StaticFiles,
                &spa("/app/dist").replace("/app/dist", "dist")
            ),
            Err(StaticFilesFallbackReason::CaddyfileChanged)
        );
        assert_eq!(
            classify_caddyfile(
                RailpackCaddyImage::SinglePageApp,
                &staticfile_caddyfile("/app/dist", true)
            ),
            Err(StaticFilesFallbackReason::CaddyfileChanged)
        );
    }

    #[test]
    fn a_root_outside_app_keeps_the_container() {
        for root in [
            "/",
            "/etc",
            "/application",
            "/app/../etc",
            "../etc",
            "dist/../..",
        ] {
            let caddyfile = if root.starts_with('/') {
                spa(root)
            } else {
                staticfile_caddyfile(root, false)
            };
            let image = if root.starts_with('/') {
                RailpackCaddyImage::SinglePageApp
            } else {
                RailpackCaddyImage::StaticFiles
            };
            assert_eq!(
                classify_caddyfile(image, &caddyfile),
                Err(StaticFilesFallbackReason::RootOutsideApp),
                "{root}"
            );
        }
    }

    /// The route repeats the template's headers, so each must be a line of it.
    #[test]
    fn every_header_the_route_writes_is_a_line_of_its_template() {
        for (kind, template) in [
            (SiteKind::SinglePageApp, SPA_TEMPLATE),
            (
                SiteKind::StaticFiles {
                    index_fallback: false,
                },
                STATICFILE_TEMPLATE,
            ),
        ] {
            let lines = normalize(template);
            for (name, value) in kind.headers() {
                let line = format!("{name} {value}");
                assert!(lines.contains(&line), "{line}");
            }
        }
        assert_eq!(SiteKind::SinglePageApp.headers().len(), 1);
        assert!(SiteKind::SinglePageApp.index_fallback());
        assert!(!SiteKind::SinglePageApp.error_pages());
        assert!(
            SiteKind::StaticFiles {
                index_fallback: false
            }
            .error_pages()
        );
    }
}
