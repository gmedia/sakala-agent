//! Creates and removes the temporary export role, on its own superuser
//! connection so a dump of ten minutes blocks no other database command.

use std::time::Duration;

use postgres_protocol::password::scram_sha_256;
use sakala_agent_core::ports::{RuntimeExecutionError, SecretString};
use sakala_agent_protocol::{
    ExportDatabasePayload, ManagedName, databases::error_codes, export_error_codes,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_postgres::error::SqlState;
use tracing::warn;
use uuid::Uuid;

use super::sql::{self, ExportRoleName};
use crate::database::{PostgresAdminConfig, connect, postgres_error};

/// Kept for connecting after the role was made, on top of the dump's limit.
const LOGIN_MARGIN: Duration = Duration::from_secs(300);

/// Longest wait for a lock a tenant holds while its grants are removed.
const CLEANUP_LOCK_TIMEOUT: &str = "SET lock_timeout = '5s'";

/// What `pg_dump` logs in with. The password lives only in this process and in
/// the container's environment.
pub struct ExportLogin {
    pub role: ExportRoleName,
    pub password: SecretString,
    pub port: u16,
}

pub struct ExportRoles {
    admin: PostgresAdminConfig,
}

impl ExportRoles {
    pub fn new(admin: PostgresAdminConfig) -> Self {
        Self { admin }
    }

    /// Whether the instance can run exports.
    pub async fn check(&self) -> Result<(), RuntimeExecutionError> {
        let client = connect(&self.admin, None).await?;
        let row = client
            .query_one(sql::EXPORT_PREREQUISITES, &[])
            .await
            .map_err(postgres_error)?;
        let missing = if !row.get::<_, bool>(0) {
            "the admin user is not a superuser"
        } else if row.get::<_, i32>(1) < sql::MIN_EXPORT_SERVER_VERSION_NUM {
            "exports need PostgreSQL 16 or newer"
        } else if !row.get::<_, bool>(2) {
            "pg_hba.conf has no rule that admits /^x_[a-z0-9]+$ to /^p_[a-z0-9]+$ from 127.0.0.1/32"
        } else {
            return Ok(());
        };
        Err(RuntimeExecutionError::new(
            error_codes::DATABASE_ADMIN_UNAVAILABLE,
            missing,
        ))
    }

    /// Checks the owner and the size, then makes the role. The server gets a
    /// SCRAM verifier, never the password.
    pub async fn create(
        &self,
        role: &ExportRoleName,
        payload: &ExportDatabasePayload,
        dump_limit: Duration,
    ) -> Result<ExportLogin, RuntimeExecutionError> {
        let mut client = connect(&self.admin, None).await?;
        let database = &payload.database;
        let row = client
            .query_opt(sql::DATABASE_OWNER_AND_SIZE, &[&database.as_str()])
            .await
            .map_err(postgres_error)?
            .ok_or_else(|| {
                RuntimeExecutionError::new(
                    error_codes::DATABASE_NOT_FOUND,
                    format!("database {database} does not exist"),
                )
            })?;
        if row.get::<_, String>(0) != payload.role.as_str() {
            return Err(RuntimeExecutionError::new(
                error_codes::DATABASE_CONFLICT,
                format!("database {database} belongs to another role"),
            ));
        }
        let size = u64::try_from(row.get::<_, i64>(1)).unwrap_or_default();
        if size > payload.limits.database_bytes {
            return Err(RuntimeExecutionError::new(
                export_error_codes::DATABASE_TOO_LARGE,
                format!(
                    "the database is {size} bytes, above the export limit of {}",
                    payload.limits.database_bytes
                ),
            ));
        }
        let port = client
            .query_one(sql::SERVER_PORT, &[])
            .await
            .map_err(postgres_error)?
            .get::<_, i32>(0);
        let port = u16::try_from(port).map_err(|_| failed("the server port is invalid"))?;

        let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let valid_until = (OffsetDateTime::now_utc() + dump_limit + LOGIN_MARGIN)
            .format(&Rfc3339)
            .map_err(|_| failed("the role's expiry could not be written"))?;
        let transaction = client.transaction().await.map_err(postgres_error)?;
        for statement in sql::create(
            role,
            database,
            &payload.role,
            &scram_sha_256(password.as_bytes()),
            &valid_until,
        ) {
            transaction
                .batch_execute(&statement)
                .await
                .map_err(postgres_error)?;
        }
        transaction.commit().await.map_err(postgres_error)?;
        Ok(ExportLogin {
            role: role.clone(),
            password: SecretString::new(password),
            port,
        })
    }

    /// Every export role on the instance, running or left behind.
    pub async fn leftovers(&self) -> Result<Vec<String>, RuntimeExecutionError> {
        let client = connect(&self.admin, None).await?;
        let rows = client
            .query(sql::EXPORT_ROLES, &[&sql::EXPORT_ROLE_PATTERN])
            .await
            .map_err(postgres_error)?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    /// Leaves a role that can neither log in nor read anything. Needs no lock
    /// a tenant can hold. False when the role is already gone.
    pub async fn disarm(&self, role: &str) -> Result<bool, RuntimeExecutionError> {
        let client = connect(&self.admin, None).await?;
        disarm(&client, role).await
    }

    /// Disarms the role first, so it is harmless even when the rest fails,
    /// then removes what any tenant granted to it, then the role. Succeeds
    /// when the role is already gone.
    pub async fn remove(&self, role: &str) -> Result<(), RuntimeExecutionError> {
        let client = connect(&self.admin, None).await?;
        if !disarm(&client, role).await? {
            return Ok(());
        }
        for row in client
            .query(sql::DEPENDENT_DATABASES, &[&role])
            .await
            .map_err(postgres_error)?
        {
            let name: String = row.get(0);
            let Ok(database) = ManagedName::parse(&name) else {
                warn!(database = %name, "an export role is referred to outside managed databases");
                continue;
            };
            client
                .batch_execute(&sql::allow_connections(&database))
                .await
                .map_err(postgres_error)?;
            self.drop_owned(&database, role).await?;
        }
        // Privileges on databases themselves are shared objects, removed from
        // any connection.
        client
            .batch_execute(&sql::drop_owned(role))
            .await
            .map_err(postgres_error)?;
        client
            .batch_execute(&sql::drop_role(role))
            .await
            .map_err(postgres_error)
    }

    /// Removes what the database's tenant granted to the role.
    async fn drop_owned(
        &self,
        database: &ManagedName,
        role: &str,
    ) -> Result<(), RuntimeExecutionError> {
        let tenant = connect(&self.admin, Some(database)).await?;
        tenant
            .batch_execute(CLEANUP_LOCK_TIMEOUT)
            .await
            .map_err(postgres_error)?;
        tenant
            .batch_execute(&sql::drop_owned(role))
            .await
            .map_err(postgres_error)
    }
}

async fn disarm(
    client: &tokio_postgres::Client,
    role: &str,
) -> Result<bool, RuntimeExecutionError> {
    match client.batch_execute(&sql::disarm(role)).await {
        Ok(()) => {}
        Err(error) if error.code() == Some(&SqlState::UNDEFINED_OBJECT) => return Ok(false),
        Err(error) => return Err(postgres_error(error)),
    }
    for row in client
        .query(sql::MEMBERSHIPS, &[&role])
        .await
        .map_err(postgres_error)?
    {
        client
            .batch_execute(&sql::revoke_membership(row.get(0), role))
            .await
            .map_err(postgres_error)?;
    }
    client
        .query_one(sql::END_SESSIONS, &[&role])
        .await
        .map_err(postgres_error)?;
    Ok(true)
}

fn failed(message: &str) -> RuntimeExecutionError {
    RuntimeExecutionError::new(export_error_codes::FAILED, message)
}
