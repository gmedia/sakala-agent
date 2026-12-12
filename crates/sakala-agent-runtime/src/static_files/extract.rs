//! Writes the files of a `docker cp` archive into a folder the router serves,
//! refusing anything but plain files and directories.
//!
//! The archive comes from an image the project built, so every name and type
//! in it is untrusted. Entries are read with the `tar` crate and written one by
//! one, never unpacked by the crate: a path may only hold plain components
//! (no root, no `..`), and only a regular file or a directory is written. A
//! symlink, a hard link, a device, a FIFO, or any other entry type makes the
//! whole site fall back to a container, because the router would serve it
//! differently from Caddy in the container, or reach outside the folder.
//! Ownership, modes, and extended attributes from the archive are ignored:
//! files are `0644` and directories `0755`, owned by the Agent. The content of
//! `.git` and `.env*` at any depth is never written: each such file becomes an
//! empty file of the same name, which the router hides as Railpack's Caddyfile
//! does. The name has to stay, because `try_files` sees it before the hiding:
//! without it a single-page app would answer `/.env` with its index page
//! instead of the 404 it answers in its container.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

use sakala_agent_protocol::StaticFilesFallbackReason;
use tar::{Archive, EntryType};

/// Mode of every file written.
pub(crate) const FILE_MODE: u32 = 0o644;
/// Mode of every directory written.
pub(crate) const DIRECTORY_MODE: u32 = 0o755;
/// Names the router hides, whose content is never copied: the exact name, at
/// any depth.
const HIDDEN_NAME: &str = ".git";
/// The name prefix the router hides, whose content is never copied, at any depth.
const HIDDEN_PREFIX: &str = ".env";

/// The most a site may hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtractLimits {
    /// Bytes of file content, added up.
    pub max_bytes: u64,
    /// Files and directories, the folder itself not counted.
    pub max_entries: u64,
}

/// What was written.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Extracted {
    pub files: u64,
    pub directories: u64,
    pub bytes: u64,
}

#[derive(Debug)]
pub(crate) enum ExtractError {
    /// The archive holds something the router must not serve.
    Refused(StaticFilesFallbackReason),
    /// Reading the archive or writing the folder failed.
    Io(io::Error),
}

impl From<io::Error> for ExtractError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Writes every entry of `archive` under `destination`, an empty directory
/// the caller created. On an error, `destination` may hold part of the
/// archive; the caller removes it.
pub(crate) fn extract(
    archive: impl Read,
    destination: &Path,
    limits: ExtractLimits,
) -> Result<Extracted, ExtractError> {
    let refused = |reason| Err(ExtractError::Refused(reason));
    let mut archive = Archive::new(archive);
    let mut extracted = Extracted::default();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if !matches!(kind, EntryType::Regular | EntryType::Directory) {
            return refused(StaticFilesFallbackReason::UnsupportedEntry);
        }
        let Some(relative) = safe_relative_path(&entry.path()?) else {
            return refused(StaticFilesFallbackReason::UnsupportedEntry);
        };
        // `./` names the folder itself.
        if relative.as_os_str().is_empty() {
            continue;
        }
        // Kept by name, never by content: the router hides it as Caddy in the
        // container does, and `try_files` must still find it there, or a
        // single-page app would answer `/.env` with its index page.
        let hidden = is_hidden(&relative);
        if extracted.files + extracted.directories >= limits.max_entries {
            return refused(StaticFilesFallbackReason::TooManyEntries);
        }
        let target = destination.join(&relative);
        if kind == EntryType::Directory {
            create_directory(&target)?;
            extracted.directories += 1;
            continue;
        }
        // The entry's size, which a PAX record overrides for files of 8 GiB
        // and more; the header's own field says 0 for them.
        let size = if hidden { 0 } else { entry.size() };
        if extracted.bytes.saturating_add(size) > limits.max_bytes {
            return refused(StaticFilesFallbackReason::TooLarge);
        }
        if let Some(parent) = target.parent() {
            create_directories(destination, parent)?;
        }
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(&target)
        {
            Ok(file) => file,
            // A name the archive holds twice, or a file over a directory.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return refused(StaticFilesFallbackReason::UnsupportedEntry);
            }
            Err(error) => return Err(error.into()),
        };
        let written = io::copy(&mut (&mut entry).take(size), &mut file)?;
        if written != size {
            return Err(ExtractError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the archive ended inside a file",
            )));
        }
        finish_file(&file, entry.header().mtime().ok())?;
        extracted.files += 1;
        extracted.bytes += size;
    }
    Ok(extracted)
}

/// The path without `./`, when every other component is a plain name that is
/// valid UTF-8. `None` for a root, a `..`, or a Windows prefix.
fn safe_relative_path(path: &Path) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => relative.push(name.to_str()?),
            Component::RootDir | Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(relative)
}

fn is_hidden(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| name == HIDDEN_NAME || name.starts_with(HIDDEN_PREFIX))
    })
}

/// Directories the archive did not list come before their files. Only names
/// under `destination` are created, and none of them can be a symlink, since
/// nothing here ever writes one.
fn create_directories(destination: &Path, directory: &Path) -> io::Result<()> {
    let Ok(relative) = directory.strip_prefix(destination) else {
        return Err(io::Error::other("a directory outside the site"));
    };
    let mut current = destination.to_path_buf();
    for component in relative.components() {
        current.push(component);
        create_directory(&current)?;
    }
    Ok(())
}

fn create_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a directory over a file",
                ));
            }
        }
        Err(error) => return Err(error),
    }
    // The umask could have narrowed it, and the router reads as another user.
    fs::set_permissions(path, fs::Permissions::from_mode(DIRECTORY_MODE))
}

/// The mode exactly, whatever the umask, and the modification time from the
/// archive, which Caddy turns into `Last-Modified` and `ETag` as it does in
/// the container.
fn finish_file(file: &File, mtime: Option<u64>) -> io::Result<()> {
    file.set_permissions(fs::Permissions::from_mode(FILE_MODE))?;
    if let Some(modified) =
        mtime.and_then(|seconds| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
    {
        file.set_modified(modified)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use tar::{Builder, Header};
    use tempfile::TempDir;

    use super::*;

    const LIMITS: ExtractLimits = ExtractLimits {
        max_bytes: 1_024,
        max_entries: 16,
    };
    const MTIME: u64 = 1_700_000_000;

    fn header(kind: EntryType, size: u64, mode: u32) -> Header {
        let mut header = Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(mode);
        header.set_mtime(MTIME);
        header.set_uid(0);
        header.set_gid(0);
        header
    }

    /// An archive shaped like what `docker cp <container>:<dir>/. -` prints.
    struct ArchiveBuilder(Builder<Vec<u8>>);

    impl ArchiveBuilder {
        fn new() -> Self {
            let mut builder = Self(Builder::new(Vec::new()));
            builder.directory("./");
            builder
        }

        fn directory(&mut self, name: &str) -> &mut Self {
            let mut header = header(EntryType::Directory, 0, 0o700);
            self.0
                .append_data(&mut header, name, io::empty())
                .expect("directory");
            self
        }

        fn file(&mut self, name: &str, content: &[u8]) -> &mut Self {
            let mut header = header(EntryType::Regular, content.len() as u64, 0o4777);
            self.0
                .append_data(&mut header, name, content)
                .expect("file");
            self
        }

        /// A name `append_data` would refuse, written into the header directly.
        fn raw(&mut self, name: &[u8], kind: EntryType, content: &[u8]) -> &mut Self {
            let mut header = header(kind, content.len() as u64, 0o644);
            let field = &mut header.as_old_mut().name;
            field.fill(0);
            field[..name.len()].copy_from_slice(name);
            header.set_cksum();
            self.0.append(&header, content).expect("raw entry");
            self
        }

        fn link(&mut self, kind: EntryType, name: &str, target: &str) -> &mut Self {
            let mut header = header(kind, 0, 0o777);
            self.0.append_link(&mut header, name, target).expect("link");
            self
        }

        fn bytes(&mut self) -> Vec<u8> {
            std::mem::replace(&mut self.0, Builder::new(Vec::new()))
                .into_inner()
                .expect("archive")
        }
    }

    fn extract_into(
        archive: Vec<u8>,
        limits: ExtractLimits,
    ) -> (TempDir, Result<Extracted, ExtractError>) {
        let destination = TempDir::new().expect("destination");
        let result = extract(archive.as_slice(), destination.path(), limits);
        (destination, result)
    }

    fn refusal(result: Result<Extracted, ExtractError>) -> StaticFilesFallbackReason {
        match result {
            Err(ExtractError::Refused(reason)) => reason,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn writes_plain_files_and_directories_with_fixed_modes_and_the_archive_time() {
        let archive = ArchiveBuilder::new()
            .file("./index.html", b"<p>home</p>")
            .directory("./assets/")
            .file("./assets/app.js", b"console.log(1)")
            // A file whose directory the archive never listed.
            .file("./docs/guide/intro.html", b"intro")
            .bytes();
        let (destination, result) = extract_into(archive, LIMITS);

        assert_eq!(
            result.expect("extracted"),
            Extracted {
                files: 3,
                directories: 1,
                bytes: 30,
            }
        );
        let root = destination.path();
        assert_eq!(
            fs::read(root.join("index.html")).expect("read"),
            b"<p>home</p>"
        );
        assert_eq!(
            fs::read(root.join("docs/guide/intro.html")).expect("read"),
            b"intro"
        );
        let file = fs::metadata(root.join("assets/app.js")).expect("metadata");
        assert_eq!(file.mode() & 0o7777, FILE_MODE);
        assert_eq!(file.mtime(), MTIME as i64);
        for directory in ["assets", "docs", "docs/guide"] {
            let metadata = fs::metadata(root.join(directory)).expect("metadata");
            assert_eq!(metadata.mode() & 0o7777, DIRECTORY_MODE, "{directory}");
        }
    }

    #[test]
    fn git_and_env_files_keep_their_names_but_never_their_content() {
        let archive = ArchiveBuilder::new()
            .file("./index.html", b"ok")
            .file("./.env", b"SECRET=1")
            .file("./.env.production", b"SECRET=2")
            .directory("./.git/")
            .file("./.git/config", b"[core]")
            .file("./nested/.env.local", b"SECRET=3")
            .file("./nested/.gitignore", b"kept")
            .bytes();
        let (destination, result) = extract_into(archive, LIMITS);

        let extracted = result.expect("extracted");
        assert_eq!((extracted.files, extracted.bytes), (6, 6));
        let root = destination.path();
        assert_eq!(fs::read(root.join("index.html")).expect("read"), b"ok");
        assert_eq!(
            fs::read(root.join("nested/.gitignore")).expect("read"),
            b"kept"
        );
        for hidden in [
            ".env",
            ".env.production",
            ".git/config",
            "nested/.env.local",
        ] {
            let metadata = fs::metadata(root.join(hidden)).expect(hidden);
            assert_eq!(metadata.len(), 0, "{hidden}");
            assert_eq!(metadata.mode() & 0o7777, FILE_MODE, "{hidden}");
        }
        assert!(root.join(".git").is_dir());
    }

    #[test]
    fn links_devices_and_other_entries_fall_back_to_a_container() {
        for kind in [EntryType::Symlink, EntryType::Link] {
            let archive = ArchiveBuilder::new()
                .file("./index.html", b"ok")
                .link(kind, "./passwd", "/etc/passwd")
                .bytes();
            let (destination, result) = extract_into(archive, LIMITS);
            assert_eq!(refusal(result), StaticFilesFallbackReason::UnsupportedEntry);
            assert!(fs::symlink_metadata(destination.path().join("passwd")).is_err());
        }
        for kind in [
            EntryType::Char,
            EntryType::Block,
            EntryType::Fifo,
            EntryType::Continuous,
            EntryType::XGlobalHeader,
        ] {
            let archive = ArchiveBuilder::new().raw(b"./device", kind, b"").bytes();
            let (_destination, result) = extract_into(archive, LIMITS);
            assert_eq!(
                refusal(result),
                StaticFilesFallbackReason::UnsupportedEntry,
                "{kind:?}"
            );
        }
        // The crate itself refuses a sparse entry without its sparse map.
        let archive = ArchiveBuilder::new()
            .raw(b"./sparse", EntryType::GNUSparse, b"")
            .bytes();
        assert!(extract_into(archive, LIMITS).1.is_err());
    }

    #[test]
    fn a_path_that_leaves_the_folder_is_refused_before_anything_is_written() {
        let outside = TempDir::new().expect("outside");
        let escape = format!("{}/escaped", outside.path().display());
        for name in [
            b"../escaped".as_slice(),
            b"./a/../../escaped",
            escape.as_bytes(),
            b"/etc/cron.d/escaped",
        ] {
            let archive = ArchiveBuilder::new()
                .raw(name, EntryType::Regular, b"x")
                .bytes();
            let (destination, result) = extract_into(archive, LIMITS);
            assert_eq!(
                refusal(result),
                StaticFilesFallbackReason::UnsupportedEntry,
                "{}",
                String::from_utf8_lossy(name)
            );
            assert!(
                !destination
                    .path()
                    .parent()
                    .expect("parent")
                    .join("escaped")
                    .exists()
            );
        }
        assert!(!outside.path().join("escaped").exists());
    }

    #[test]
    fn a_name_that_is_not_utf8_or_appears_twice_is_refused() {
        let archive = ArchiveBuilder::new()
            .raw(b"./caf\xe9.html", EntryType::Regular, b"x")
            .bytes();
        assert_eq!(
            refusal(extract_into(archive, LIMITS).1),
            StaticFilesFallbackReason::UnsupportedEntry
        );
        let archive = ArchiveBuilder::new()
            .file("./index.html", b"one")
            .file("./index.html", b"two")
            .bytes();
        assert_eq!(
            refusal(extract_into(archive, LIMITS).1),
            StaticFilesFallbackReason::UnsupportedEntry
        );
    }

    #[test]
    fn the_size_and_entry_limits_hold() {
        let archive = ArchiveBuilder::new()
            .file("./a.bin", &[0; 600])
            .file("./b.bin", &[0; 600])
            .bytes();
        assert_eq!(
            refusal(extract_into(archive, LIMITS).1),
            StaticFilesFallbackReason::TooLarge
        );

        let mut builder = ArchiveBuilder::new();
        for index in 0..=LIMITS.max_entries {
            builder.file(&format!("./{index}.html"), b"x");
        }
        assert_eq!(
            refusal(extract_into(builder.bytes(), LIMITS).1),
            StaticFilesFallbackReason::TooManyEntries
        );

        // Exactly at both limits is fine.
        let exact = ExtractLimits {
            max_bytes: 4,
            max_entries: 3,
        };
        let archive = ArchiveBuilder::new()
            .directory("./d/")
            .file("./d/a", b"ab")
            .file("./b", b"cd")
            .bytes();
        assert_eq!(
            extract_into(archive, exact).1.expect("extracted"),
            Extracted {
                files: 2,
                directories: 1,
                bytes: 4,
            }
        );
    }

    /// Go's archive/tar, which Docker uses, writes the size of a file of 8 GiB
    /// or more only in a PAX record and leaves 0 in the header.
    #[test]
    fn the_size_limit_reads_the_pax_size_not_the_header_field() {
        const BLOCK: usize = 512;
        const BODY: usize = 2_000;
        let mut builder = ArchiveBuilder::new();
        builder.raw(b"./pax", EntryType::XHeader, b"13 size=2000\n");
        let mut file = header(EntryType::Regular, 0, 0o644);
        file.set_path("./huge.bin").expect("path");
        file.set_cksum();
        let archive = builder.0.get_mut();
        archive.extend_from_slice(file.as_bytes());
        archive.extend(std::iter::repeat_n(0, BODY.div_ceil(BLOCK) * BLOCK));
        let (destination, result) = extract_into(builder.bytes(), LIMITS);
        assert_eq!(refusal(result), StaticFilesFallbackReason::TooLarge);
        assert!(!destination.path().join("huge.bin").exists());
    }

    #[test]
    fn a_truncated_archive_is_an_error() {
        let mut archive = ArchiveBuilder::new()
            .file("./big.html", &[b'x'; 900])
            .bytes();
        archive.truncate(1_200);
        assert!(matches!(
            extract_into(archive, LIMITS).1,
            Err(ExtractError::Io(_))
        ));
    }
}
