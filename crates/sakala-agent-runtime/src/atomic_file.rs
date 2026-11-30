//! Replaces a file so that a reader, a crash, or a power cut sees the old
//! content or the new, never a mix and never an empty file.
//!
//! The content goes to a temporary file in the same directory
//! (`tempfile::NamedTempFile`, a fresh name each time), which is flushed to
//! disk and renamed over the target; then the directory is flushed so the
//! rename itself survives a power cut. A failed write removes its temporary
//! file. Temporary names are `.<file name>.<random>.tmp`, which no reader of
//! these directories takes for one of its files.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, Permissions},
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// Mode `File::create` asks for. The umask narrows it as usual.
const CREATE_MODE: u32 = 0o666;
const TEMPORARY_SUFFIX: &str = ".tmp";

/// Permissions of the written file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileMode {
    /// `0o666` less the process umask, as `File::create` and `fs::write` give.
    Umask,
    /// Exactly this mode, whatever the umask.
    Exact(u32),
}

/// Replaces `path` with `contents` atomically and durably. The parent
/// directory must exist.
pub async fn write(
    path: impl Into<PathBuf>,
    contents: impl Into<Vec<u8>>,
    mode: FileMode,
) -> io::Result<()> {
    let path = path.into();
    let contents = contents.into();
    tokio::task::spawn_blocking(move || write_blocking(&path, &contents, mode))
        .await
        .map_err(io::Error::other)?
}

fn write_blocking(path: &Path, contents: &[u8], mode: FileMode) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        )
    })?;
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let create_mode = match mode {
        FileMode::Umask => CREATE_MODE,
        FileMode::Exact(mode) => mode,
    };

    let mut temporary = tempfile::Builder::new()
        .prefix(&temporary_prefix(name))
        .suffix(TEMPORARY_SUFFIX)
        .permissions(Permissions::from_mode(create_mode))
        .tempfile_in(directory)?;
    temporary.write_all(contents)?;
    if let FileMode::Exact(mode) = mode {
        temporary
            .as_file()
            .set_permissions(Permissions::from_mode(mode))?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    fs::File::open(directory)?.sync_all()
}

/// `.<file name>.`: hidden, and never ending like the file it replaces.
fn temporary_prefix(name: &OsStr) -> OsString {
    let mut prefix = OsString::from(".");
    prefix.push(name);
    prefix.push(".");
    prefix
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    const PERMISSION_BITS: u32 = 0o7777;

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).expect("metadata").mode() & PERMISSION_BITS
    }

    fn leftovers(directory: &Path) -> Vec<String> {
        fs::read_dir(directory)
            .expect("directory")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.ends_with(TEMPORARY_SUFFIX))
            .collect()
    }

    #[tokio::test]
    async fn creates_and_replaces_the_file_without_leaving_a_temporary_one() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("routes.caddy");

        write(&path, "old", FileMode::Umask).await.expect("create");
        assert_eq!(fs::read_to_string(&path).expect("read"), "old");
        write(&path, "new", FileMode::Umask).await.expect("replace");

        assert_eq!(fs::read_to_string(&path).expect("read"), "new");
        assert!(leftovers(directory.path()).is_empty());
    }

    #[tokio::test]
    async fn an_exact_mode_is_kept_whatever_the_old_file_had() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("admin.secret");
        fs::write(&path, "old").expect("old file");
        fs::set_permissions(&path, Permissions::from_mode(0o644)).expect("chmod");

        write(&path, "secret", FileMode::Exact(0o600))
            .await
            .expect("write");
        assert_eq!(mode_of(&path), 0o600);

        write(&path, "shared", FileMode::Exact(0o644))
            .await
            .expect("write");
        assert_eq!(mode_of(&path), 0o644);
    }

    #[tokio::test]
    async fn the_umask_mode_matches_what_fs_write_creates() {
        let directory = tempfile::tempdir().expect("tempdir");
        let reference = directory.path().join("reference");
        fs::write(&reference, "x").expect("reference file");
        let path = directory.path().join("status.json");

        write(&path, "{}", FileMode::Umask).await.expect("write");

        assert_eq!(mode_of(&path), mode_of(&reference));
    }

    #[tokio::test]
    async fn a_failed_write_leaves_the_old_file_and_no_temporary_one() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("routes.caddy");
        write(&path, "old", FileMode::Umask).await.expect("create");
        // A directory in the way makes the rename fail after the temporary
        // file was written.
        let blocked = directory.path().join("blocked");
        fs::create_dir(&blocked).expect("directory");
        fs::write(blocked.join("inside"), "x").expect("file inside");

        write(&blocked, "new", FileMode::Umask)
            .await
            .expect_err("a non-empty directory cannot be replaced by a file");

        assert_eq!(fs::read_to_string(&path).expect("read"), "old");
        assert!(leftovers(directory.path()).is_empty());
    }

    #[tokio::test]
    async fn a_missing_directory_is_an_error() {
        let directory = tempfile::tempdir().expect("tempdir");

        write(directory.path().join("absent/file"), "x", FileMode::Umask)
            .await
            .expect_err("the parent must exist");
    }

    #[test]
    fn the_temporary_name_is_hidden_and_does_not_end_like_the_target() {
        let prefix = temporary_prefix(OsStr::new("0b1d.Caddyfile"));
        assert_eq!(prefix, ".0b1d.Caddyfile.");
        let name = format!("{}abc123{TEMPORARY_SUFFIX}", prefix.to_string_lossy());
        assert!(!name.ends_with(".Caddyfile"), "{name}");
    }
}
