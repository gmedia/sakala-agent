//! Exports of managed databases: one `pg_dump` file per `ExportDatabase`,
//! uploaded to the platform's own bucket through a URL the control plane
//! signed.
//!
//! A node takes this command only while it advertises
//! [`DATABASE_EXPORTS_CAPABILITY`]. The upload URL is a credential: whoever has
//! it can write that one object. It is checked here against the shape the
//! control plane signs, and it is never printed or serialized.

use std::fmt;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{ManagedName, databases::InvalidManagedName};

/// Capability of a node that can export its managed databases right now: it
/// runs both PostgreSQL and the object storage, exports are turned on, and
/// `pg_hba.conf` and the export bucket are in place.
pub const DATABASE_EXPORTS_CAPABILITY: &str = "database-exports";

/// The platform's bucket for export files. Outside the pattern of managed
/// buckets, so it is never reported, backed up, or reachable by a tenant key.
pub const DATABASE_EXPORTS_BUCKET: &str = "x-database-exports";

/// Longest upload URL accepted, in bytes.
const UPLOAD_URL_MAX_LENGTH: usize = 4_096;

/// The query parameter every presigned S3 URL carries.
const SIGNATURE_PARAMETER: &str = "X-Amz-Signature";

/// Random characters of an object key: 128 bits in lowercase hex.
const KEY_RANDOM_LENGTH: usize = 32;

/// Digits of the expiry in an object key: Unix seconds until the year 2286.
const KEY_EXPIRY_LENGTH: usize = 10;

/// Failure codes of `ExportDatabase`, sent as `error_code` on `fail`, next to
/// `database_admin_unavailable`, `database_not_found`, `database_conflict`,
/// `database_name_invalid`, and `invalid_runtime_command`.
pub mod export_error_codes {
    /// The upload URL is not one for the export bucket of this node.
    pub const UPLOAD_URL_INVALID: &str = "database_export_url_invalid";
    /// The database is larger than `limits.database_bytes`; `pg_dump` never
    /// started.
    pub const DATABASE_TOO_LARGE: &str = "database_export_database_too_large";
    /// The dump passed `limits.file_bytes` and was stopped.
    pub const FILE_TOO_LARGE: &str = "database_export_file_too_large";
    /// `pg_dump` ran out of memory on one large row.
    pub const ROW_TOO_LARGE: &str = "database_export_row_too_large";
    /// PostgreSQL refused the connection or a read.
    pub const REFUSED: &str = "database_export_refused";
    /// The dump passed `limits.timeout_seconds` and was stopped.
    pub const TIMEOUT: &str = "database_export_timeout";
    /// A table stayed locked, for example by a migration.
    pub const LOCK_TIMEOUT: &str = "database_export_lock_timeout";
    /// The node's disk has no room for the file; `pg_dump` never started.
    pub const DISK_FULL: &str = "database_export_disk_full";
    /// The export bucket refused the file because of its quota.
    pub const STORAGE_FULL: &str = "database_export_storage_full";
    /// The object storage on the node cannot be reached; `pg_dump` never
    /// started.
    pub const STORAGE_UNAVAILABLE: &str = "database_export_storage_unavailable";
    /// The file could not be uploaded.
    pub const UPLOAD_FAILED: &str = "database_export_upload_failed";
    /// Another export runs on the node; `pg_dump` never started.
    pub const BUSY: &str = "database_export_busy";
    /// The control plane or the agent's shutdown stopped the export. The code
    /// every cancelled command fails with.
    pub const CANCELLED: &str = "runtime_cancelled";
    /// `pg_dump` failed for another reason.
    pub const FAILED: &str = "database_export_failed";
}

/// Name of an export file: `e<expiry>-<random>.dump`, where the expiry is Unix
/// seconds. The expiry is in the name so the node can delete an old file
/// without asking the control plane.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(into = "String")]
pub struct ExportObjectKey {
    value: String,
    expires_at: i64,
}

impl ExportObjectKey {
    /// Accepts exactly `^e[0-9]{10}-[0-9a-f]{32}\.dump$`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let (expiry, random) = value
            .strip_prefix('e')?
            .strip_suffix(".dump")?
            .split_once('-')?;
        let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
        let hex = |text: &str| {
            text.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        if expiry.len() != KEY_EXPIRY_LENGTH
            || !digits(expiry)
            || random.len() != KEY_RANDOM_LENGTH
            || !hex(random)
        {
            return None;
        }
        Some(Self {
            value: value.to_owned(),
            expires_at: expiry.parse().ok()?,
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }

    /// When the file must be gone, in Unix seconds.
    #[must_use]
    pub fn expires_at(&self) -> i64 {
        self.expires_at
    }
}

impl From<ExportObjectKey> for String {
    fn from(key: ExportObjectKey) -> Self {
        key.value
    }
}

/// A presigned `PUT` for one object of [`DATABASE_EXPORTS_BUCKET`]. `Debug`
/// shows only the object key.
#[derive(Clone, Eq, PartialEq)]
pub struct ExportUploadUrl {
    url: Url,
    key: ExportObjectKey,
}

impl ExportUploadUrl {
    /// Accepts `<origin>/x-database-exports/<key>?...X-Amz-Signature=...`.
    /// Which origin is right is the node's to check ([`Self::origin`]).
    fn parse(value: &str) -> Option<Self> {
        if value.len() > UPLOAD_URL_MAX_LENGTH {
            return None;
        }
        let url = Url::parse(value).ok()?;
        let key = url
            .path()
            .strip_prefix('/')?
            .strip_prefix(DATABASE_EXPORTS_BUCKET)?
            .strip_prefix('/')
            .and_then(ExportObjectKey::parse)?;
        let plain = matches!(url.scheme(), "https" | "http")
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none();
        let signed = url
            .query_pairs()
            .any(|(name, value)| name == SIGNATURE_PARAMETER && !value.is_empty());
        (plain && signed).then_some(Self { url, key })
    }

    #[must_use]
    pub fn key(&self) -> &ExportObjectKey {
        &self.key
    }

    /// `https://host[:port]`, to compare with the node's public endpoint.
    #[must_use]
    pub fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }

    /// The `Host` the signature covers.
    #[must_use]
    pub fn host_header(&self) -> String {
        let host = self.url.host_str().unwrap_or_default();
        match self.url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        }
    }

    /// Path and query, with the signature. A credential: never log it.
    #[must_use]
    pub fn expose_path_and_query(&self) -> &str {
        &self.url[url::Position::BeforePath..url::Position::AfterQuery]
    }
}

impl fmt::Debug for ExportUploadUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[REDACTED upload of {}]", self.key.as_str())
    }
}

/// What the control plane allows one export to take.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub struct ExportLimits {
    /// Largest `pg_database_size()` that is exported.
    pub database_bytes: u64,
    /// Largest dump file.
    pub file_bytes: u64,
    /// Longest `pg_dump` run.
    pub timeout_seconds: u64,
}

/// Payload of `ExportDatabase`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportDatabasePayload {
    pub database: ManagedName,
    /// The database's owner. The temporary export role becomes its member.
    pub role: ManagedName,
    pub upload_url: ExportUploadUrl,
    pub limits: ExportLimits,
}

/// Why an `ExportDatabase` payload was refused. No variant holds the URL.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportPayloadError {
    /// Not an object with the expected fields.
    Malformed,
    /// A limit is 0.
    LimitInvalid,
    /// The named field is not a managed name.
    NameInvalid(&'static str),
    UploadUrlInvalid,
}

impl ExportPayloadError {
    /// The `error_code` the command fails with.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Malformed | Self::LimitInvalid => "invalid_runtime_command",
            Self::NameInvalid(_) => crate::databases::error_codes::DATABASE_NAME_INVALID,
            Self::UploadUrlInvalid => export_error_codes::UPLOAD_URL_INVALID,
        }
    }
}

impl fmt::Display for ExportPayloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed => {
                formatter.write_str("payload needs database, role, upload_url, and limits")
            }
            Self::LimitInvalid => formatter.write_str("limits must be above 0"),
            Self::NameInvalid(field) => write!(formatter, "{field} {InvalidManagedName}"),
            Self::UploadUrlInvalid => write!(
                formatter,
                "upload_url is not a presigned URL for an object of {DATABASE_EXPORTS_BUCKET}"
            ),
        }
    }
}

impl std::error::Error for ExportPayloadError {}

#[derive(Deserialize)]
struct RawExportPayload {
    database: String,
    role: String,
    upload_url: String,
    limits: ExportLimits,
}

impl ExportDatabasePayload {
    /// Unknown fields are ignored. A serde message is not passed on: it can
    /// quote the value it stumbled over, which may be the URL.
    ///
    /// # Errors
    ///
    /// Returns the first rule the payload breaks.
    pub fn from_value(payload: &serde_json::Value) -> Result<Self, ExportPayloadError> {
        let raw =
            RawExportPayload::deserialize(payload).map_err(|_| ExportPayloadError::Malformed)?;
        let limits = raw.limits;
        if limits.database_bytes == 0 || limits.file_bytes == 0 || limits.timeout_seconds == 0 {
            return Err(ExportPayloadError::LimitInvalid);
        }
        Ok(Self {
            database: ManagedName::parse(&raw.database)
                .map_err(|_| ExportPayloadError::NameInvalid("database"))?,
            role: ManagedName::parse(&raw.role)
                .map_err(|_| ExportPayloadError::NameInvalid("role"))?,
            upload_url: ExportUploadUrl::parse(&raw.upload_url)
                .ok_or(ExportPayloadError::UploadUrlInvalid)?,
            limits,
        })
    }
}

/// Result of `ExportDatabase`. Holds the object key, never the URL.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExportDatabaseResult {
    pub database: ManagedName,
    pub object_key: ExportObjectKey,
    pub size_bytes: u64,
    /// Lowercase hex SHA-256 of the file.
    pub sha256: String,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const KEY: &str = "e1798550000-0123456789abcdef0123456789abcdef.dump";

    fn url(path: &str) -> String {
        format!("https://s3.sakala.app/{path}?X-Amz-Expires=5400&X-Amz-Signature=5ecre7")
    }

    fn payload(upload_url: &str) -> Value {
        json!({
            "database": "p_0123456789abcdef",
            "role": "p_fedcba9876543210",
            "upload_url": upload_url,
            "limits": { "database_bytes": 10, "file_bytes": 5, "timeout_seconds": 600 },
        })
    }

    #[test]
    fn an_object_key_names_its_own_expiry() {
        let key = ExportObjectKey::parse(KEY).expect("key");
        assert_eq!(key.as_str(), KEY);
        assert_eq!(key.expires_at(), 1_798_550_000);
        for invalid in [
            "",
            "e1798550000-0123456789abcdef0123456789abcdef",
            "1798550000-0123456789abcdef0123456789abcdef.dump",
            "e179855000-0123456789abcdef0123456789abcdef.dump",
            "e1798550000-0123456789ABCDEF0123456789abcdef.dump",
            "e1798550000-0123456789abcdef.dump",
            "e+798550000-0123456789abcdef0123456789abcdef.dump",
            "e1798550000-0123456789abcdef0123456789abcde/.dump",
        ] {
            assert!(ExportObjectKey::parse(invalid).is_none(), "{invalid:?}");
        }
    }

    #[test]
    fn a_valid_payload_keeps_the_url_out_of_debug_output() {
        let parsed =
            ExportDatabasePayload::from_value(&payload(&url(&format!("x-database-exports/{KEY}"))))
                .expect("payload");
        assert_eq!(parsed.upload_url.origin(), "https://s3.sakala.app");
        assert_eq!(parsed.upload_url.host_header(), "s3.sakala.app");
        assert!(
            parsed
                .upload_url
                .expose_path_and_query()
                .starts_with(&format!("/x-database-exports/{KEY}?"))
        );
        let printed = format!("{parsed:?}");
        assert!(!printed.contains("5ecre7"), "{printed}");
        assert!(!printed.contains("X-Amz"), "{printed}");
    }

    #[test]
    fn upload_urls_reach_only_the_export_bucket() {
        for invalid in [
            url(&format!("b-0123456789abcdef/{KEY}")),
            url(&format!("x-database-exports/../b-0123456789abcdef/{KEY}")),
            url(&format!("x-database-exports/sub/{KEY}")),
            url(&format!("x-database-exportsx/{KEY}")),
            url("x-database-exports/"),
            url("x-database-exports/other.dump"),
            format!("https://s3.sakala.app/x-database-exports/{KEY}"),
            format!(
                "https://user:pw@s3.sakala.app/x-database-exports/{KEY}?X-Amz-Signature=5ecre7"
            ),
            format!("file:///x-database-exports/{KEY}?X-Amz-Signature=5ecre7"),
            "not a url 5ecre7".to_owned(),
        ] {
            let error = ExportDatabasePayload::from_value(&payload(&invalid)).expect_err(&invalid);
            assert_eq!(error.code(), export_error_codes::UPLOAD_URL_INVALID);
            assert!(!error.to_string().contains("5ecre7"));
        }
    }

    #[test]
    fn a_malformed_payload_never_quotes_the_url() {
        let mut broken = payload(&url("x"));
        broken["limits"] = json!("5ecre7");
        for value in [
            broken,
            json!("https://x/?X-Amz-Signature=5ecre7"),
            Value::Null,
        ] {
            let error = ExportDatabasePayload::from_value(&value).expect_err("malformed");
            assert_eq!(error.code(), "invalid_runtime_command");
            assert!(!error.to_string().contains("5ecre7"));
        }
        let mut zero = payload(&url(&format!("x-database-exports/{KEY}")));
        zero["limits"]["file_bytes"] = json!(0);
        assert_eq!(
            ExportDatabasePayload::from_value(&zero),
            Err(ExportPayloadError::LimitInvalid)
        );
        let mut name = payload(&url(&format!("x-database-exports/{KEY}")));
        name["role"] = json!("postgres");
        assert_eq!(
            ExportDatabasePayload::from_value(&name),
            Err(ExportPayloadError::NameInvalid("role"))
        );
    }
}
