//! The SQL of the temporary export role, built without a connection.
//!
//! The role reads one tenant's database as a member of the tenant's own role.
//! It is not a superuser and not `pg_read_all_data`, which would also read the
//! password verifiers of every tenant.

use postgres_protocol::escape::{escape_identifier, escape_literal};
use sakala_agent_protocol::ManagedName;
use uuid::Uuid;

use crate::database::sql::{TENANT_DATABASE_CONNECTION_LIMIT, TENANT_TEMP_FILE_LIMIT, identifier};

/// Every name [`ExportRoleName`] makes, for the sweep. Narrower than what
/// `pg_hba.conf` admits, so an operator's own `x_...` role is left alone.
pub const EXPORT_ROLE_PATTERN: &str = "^x_[0-9a-f]{32}$";

/// First server version whose memberships take `INHERIT` and `SET` options.
pub const MIN_EXPORT_SERVER_VERSION_NUM: i32 = 160_000;

/// Export roles on the instance, in random order: a sweep that runs out of
/// time starts with other roles the next time. `$1` [`EXPORT_ROLE_PATTERN`].
pub const EXPORT_ROLES: &str =
    "SELECT rolname::text FROM pg_roles WHERE rolname ~ $1 ORDER BY random()";

/// The tenant roles an export role is a member of. `$1` role.
pub const MEMBERSHIPS: &str = "\
SELECT granted.rolname::text FROM pg_auth_members membership \
JOIN pg_roles granted ON granted.oid = membership.roleid \
JOIN pg_roles member ON member.oid = membership.member WHERE member.rolname = $1";

/// Ends every session of a role and waits up to five seconds for each to
/// be gone. `$1` role.
pub const END_SESSIONS: &str = "\
SELECT count(*) FILTER (WHERE pg_terminate_backend(pid, 5000)) FROM pg_stat_activity \
WHERE usename = $1 AND pid <> pg_backend_pid()";

/// The databases in which something refers to a role. Any tenant can create
/// such a reference with `GRANT ... TO` in its own database. `$1` role.
pub const DEPENDENT_DATABASES: &str = "\
SELECT DISTINCT d.datname::text FROM pg_shdepend s \
JOIN pg_database d ON d.oid = s.dbid JOIN pg_roles r ON r.oid = s.refobjid \
WHERE s.refclassid = 'pg_authid'::regclass AND r.rolname = $1";

/// The owner and size of one database. `$1` database.
pub const DATABASE_OWNER_AND_SIZE: &str = "\
SELECT pg_get_userbyid(datdba)::text, pg_database_size(oid) FROM pg_database WHERE datname = $1";

/// Superuser, server version, port, and whether the running `pg_hba.conf`
/// file admits export roles to managed databases from loopback.
pub const EXPORT_PREREQUISITES: &str = "\
SELECT r.rolsuper, current_setting('server_version_num')::int, \
EXISTS (SELECT 1 FROM pg_hba_file_rules WHERE error IS NULL AND type = 'host' \
AND database = ARRAY['/^p_[a-z0-9]+$'] AND user_name = ARRAY['/^x_[a-z0-9]+$'] \
AND address = '127.0.0.1' AND auth_method = 'scram-sha-256') \
FROM pg_roles r WHERE r.rolname = current_user";

/// The port the instance listens on.
pub const SERVER_PORT: &str = "SELECT current_setting('port')::int";

/// Name of one export's role: `x_` and 32 random hexadecimal characters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportRoleName(String);

impl ExportRoleName {
    #[must_use]
    pub fn new(id: Uuid) -> Self {
        Self(format!("x_{}", id.simple()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Creates the role and opens the tenant's database to it, in one
/// transaction.
///
/// `BYPASSRLS` because a table with forced row level security would otherwise
/// fail the dump. `SET FALSE` so neither the role nor a default the tenant set
/// on its database can switch the session to the tenant role.
#[must_use]
pub fn create(
    role: &ExportRoleName,
    database: &ManagedName,
    owner: &ManagedName,
    password_verifier: &str,
    valid_until: &str,
) -> Vec<String> {
    let name = escape_identifier(role.as_str());
    vec![
        format!(
            "CREATE ROLE {name} WITH LOGIN INHERIT BYPASSRLS NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION CONNECTION LIMIT 1 VALID UNTIL {} PASSWORD {}",
            escape_literal(valid_until),
            escape_literal(password_verifier)
        ),
        format!("ALTER ROLE {name} SET default_transaction_read_only = 'on'"),
        format!(
            "ALTER ROLE {name} SET temp_file_limit = {}",
            escape_literal(TENANT_TEMP_FILE_LIMIT)
        ),
        format!(
            "GRANT {} TO {name} WITH INHERIT TRUE, SET FALSE, ADMIN FALSE",
            identifier(owner)
        ),
        format!(
            "ALTER DATABASE {} WITH ALLOW_CONNECTIONS true CONNECTION LIMIT {TENANT_DATABASE_CONNECTION_LIMIT}",
            identifier(database)
        ),
    ]
}

/// Leaves a role that can neither log in nor read past row level security.
#[must_use]
pub fn disarm(role: &str) -> String {
    format!(
        "ALTER ROLE {} WITH NOLOGIN NOBYPASSRLS PASSWORD NULL",
        escape_identifier(role)
    )
}

#[must_use]
pub fn revoke_membership(tenant_role: &str, role: &str) -> String {
    format!(
        "REVOKE {} FROM {}",
        escape_identifier(tenant_role),
        escape_identifier(role)
    )
}

/// Lets the cleanup connect to a database whose owner closed it, which a
/// tenant can do from another database it may connect to.
#[must_use]
pub fn allow_connections(database: &ManagedName) -> String {
    format!(
        "ALTER DATABASE {} WITH ALLOW_CONNECTIONS true",
        identifier(database)
    )
}

/// Removes what other tenants granted to the role in the connected database.
/// The role owns nothing: it was read-only and nobody can give it an object.
#[must_use]
pub fn drop_owned(role: &str) -> String {
    format!("DROP OWNED BY {}", escape_identifier(role))
}

#[must_use]
pub fn drop_role(role: &str) -> String {
    format!("DROP ROLE IF EXISTS {}", escape_identifier(role))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(value: &str) -> ManagedName {
        ManagedName::parse(value).expect("name")
    }

    #[test]
    fn the_role_is_narrow_and_read_only() {
        let role = ExportRoleName::new(Uuid::nil());
        let statements = create(
            &role,
            &name("p_0123456789abcdef"),
            &name("p_fedcba9876543210"),
            "SCRAM-SHA-256$verifier",
            "2026-12-29T01:15:00Z",
        );
        assert_eq!(
            statements,
            [
                "CREATE ROLE \"x_00000000000000000000000000000000\" WITH LOGIN INHERIT BYPASSRLS NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION CONNECTION LIMIT 1 VALID UNTIL '2026-12-29T01:15:00Z' PASSWORD 'SCRAM-SHA-256$verifier'",
                "ALTER ROLE \"x_00000000000000000000000000000000\" SET default_transaction_read_only = 'on'",
                "ALTER ROLE \"x_00000000000000000000000000000000\" SET temp_file_limit = '1GB'",
                "GRANT \"p_fedcba9876543210\" TO \"x_00000000000000000000000000000000\" WITH INHERIT TRUE, SET FALSE, ADMIN FALSE",
                "ALTER DATABASE \"p_0123456789abcdef\" WITH ALLOW_CONNECTIONS true CONNECTION LIMIT 7",
            ]
        );
    }

    #[test]
    fn names_read_back_from_the_server_are_quoted() {
        let hostile = "x_a\"; DROP ROLE postgres; --";
        for statement in [
            disarm(hostile),
            revoke_membership(hostile, hostile),
            drop_owned(hostile),
            drop_role(hostile),
        ] {
            assert!(
                statement.contains("\"x_a\"\"; DROP ROLE postgres; --\""),
                "{statement}"
            );
        }
    }
}
