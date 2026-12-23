//! How much log Docker keeps for each container the Agent creates.
//!
//! Docker's `json-file` driver keeps everything by default, so one container
//! that prints in a loop can fill the node's disk. With `max-size` and
//! `max-file` Docker rotates instead. What the Agent reads has to survive
//! that, which sets the lower bounds here:
//!
//! - `docker logs --follow` reads the file it has open to its end, also after
//!   Docker rotated it away, and then goes on with the current file. It skips
//!   lines only when Docker rotated more than once in the meantime, so a
//!   follower loses nothing until it is a whole file behind.
//! - `docker logs --tail` and `--since` read across the files Docker still
//!   has. Right after a rotation that is all but the oldest file.
//!
//! The size is a bound on bytes, not on age: a container that prints little
//! keeps its lines for as long as it exists.

/// The driver of every container the Agent creates, whatever the daemon's
/// default is: the Agent needs `docker logs` to read back, with timestamps.
const DRIVER: &str = "json-file";

/// Default of `SAKALA_CONTAINER_LOG_MAX_SIZE_MB`. A follower that falls behind
/// a flood still reads one whole file, and a full file holds more than the
/// control plane takes of a container's output: 4 MiB a day when lines average
/// about 10 bytes or more, or 10 MiB per deployment from about 60 bytes.
/// `json-file` adds some 71 bytes to each line, and the Agent's `[runtime] `
/// prefix counts against the budget.
pub const DEFAULT_CONTAINER_LOG_MAX_SIZE_MB: u32 = 20;

/// One file must hold the 100 lines a failed deployment reports, at their
/// worst: Docker cuts lines at 16 KiB and `json-file` writes a control
/// character as six bytes, which makes 9.84 MB.
pub const MIN_CONTAINER_LOG_MAX_SIZE_MB: u32 = 10;

/// Keeps a slip of the keyboard from turning the bound off in practice.
pub const MAX_CONTAINER_LOG_MAX_SIZE_MB: u32 = 1_000;

/// Default of `SAKALA_CONTAINER_LOG_MAX_FILES`.
pub const DEFAULT_CONTAINER_LOG_MAX_FILES: u32 = 2;

/// With a single file a rotation throws every line away, the crash output of
/// a second ago included.
pub const MIN_CONTAINER_LOG_MAX_FILES: u32 = 2;

pub const MAX_CONTAINER_LOG_MAX_FILES: u32 = 10;

/// The log bound of one container: at most `max_files` files of
/// `max_size_mb` megabytes (1 MB is 1,000,000 bytes, as Docker counts).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContainerLogLimits {
    max_size_mb: u32,
    max_files: u32,
}

impl Default for ContainerLogLimits {
    fn default() -> Self {
        Self {
            max_size_mb: DEFAULT_CONTAINER_LOG_MAX_SIZE_MB,
            max_files: DEFAULT_CONTAINER_LOG_MAX_FILES,
        }
    }
}

impl ContainerLogLimits {
    /// `None` when a value is outside its range.
    #[must_use]
    pub fn new(max_size_mb: u32, max_files: u32) -> Option<Self> {
        let valid = (MIN_CONTAINER_LOG_MAX_SIZE_MB..=MAX_CONTAINER_LOG_MAX_SIZE_MB)
            .contains(&max_size_mb)
            && (MIN_CONTAINER_LOG_MAX_FILES..=MAX_CONTAINER_LOG_MAX_FILES).contains(&max_files);
        valid.then_some(Self {
            max_size_mb,
            max_files,
        })
    }

    /// The `docker run` options that set the bound.
    pub(crate) fn docker_options(self) -> [String; 6] {
        [
            "--log-driver".to_owned(),
            DRIVER.to_owned(),
            "--log-opt".to_owned(),
            format!("max-size={}m", self.max_size_mb),
            "--log-opt".to_owned(),
            format!("max-file={}", self.max_files),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_within_its_own_range() {
        assert_eq!(
            ContainerLogLimits::new(
                DEFAULT_CONTAINER_LOG_MAX_SIZE_MB,
                DEFAULT_CONTAINER_LOG_MAX_FILES
            ),
            Some(ContainerLogLimits::default())
        );
    }

    #[test]
    fn a_value_outside_its_range_is_refused() {
        assert!(ContainerLogLimits::new(10, 2).is_some());
        assert!(ContainerLogLimits::new(1_000, 10).is_some());
        for (size, files) in [(9, 2), (1_001, 2), (0, 2), (20, 1), (20, 0), (20, 11)] {
            assert_eq!(
                ContainerLogLimits::new(size, files),
                None,
                "{size} MB, {files} files"
            );
        }
    }

    /// What [`MIN_CONTAINER_LOG_MAX_SIZE_MB`] promises.
    #[test]
    fn the_smallest_file_holds_the_longest_failure_report() {
        const DOCKER_LINE_BYTES: u64 = 16 * 1_024;
        const ESCAPED_BYTE: u64 = 6;
        const ENTRY_OVERHEAD: u64 = 100;
        let report = crate::containers::docker::STARTUP_LOG_TAIL_LINES
            * (DOCKER_LINE_BYTES * ESCAPED_BYTE + ENTRY_OVERHEAD);

        assert!(report <= u64::from(MIN_CONTAINER_LOG_MAX_SIZE_MB) * 1_000_000);
    }

    #[test]
    fn docker_gets_the_driver_with_its_limits() {
        assert_eq!(
            ContainerLogLimits::new(50, 3)
                .expect("limits")
                .docker_options(),
            [
                "--log-driver",
                "json-file",
                "--log-opt",
                "max-size=50m",
                "--log-opt",
                "max-file=3"
            ]
        );
    }
}
