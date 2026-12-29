//! Proves exports of managed databases against a real PostgreSQL and a real
//! RustFS: commands go through the dispatcher the agent uses, the file is
//! uploaded with a presigned URL, and it is restored on another server as an
//! ordinary role with the commands of the user guide.
//!
//! Opt-in, because it needs a Docker daemon with host networking and pulls
//! the images sakala-deployment pins:
//!
//! ```bash
//! cargo test -p sakala-agent-runtime --test database_export_smoke_test -- --ignored --nocapture
//! ```
//!
//! `SAKALA_SMOKE_POSTGRES_IMAGE` (it needs pgvector) and
//! `SAKALA_SMOKE_RUSTFS_IMAGE` replace the images. Run it on every bump of
//! either. It starts three containers named `sakala-smdbx-...` on free loopback
//! ports and removes them at the end.

use std::{
    io::Write,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use sakala_agent_core::{
    commands::CommandDispatcher,
    ports::{
        CommandOutput, DatabaseAdmin, DatabaseExporter, RuntimeExecutionError, RuntimeReporter,
        SecretString,
    },
};
use sakala_agent_protocol::{
    AgentCommand, CommandStatus, CommandType, DATABASE_EXPORTS_BUCKET, DeploymentEvent,
    DeploymentLog, export_error_codes,
};
use sakala_agent_runtime::{
    NoopRuntimeExecutor,
    database::{PostgresAdminConfig, PostgresDatabaseAdmin},
    database_export::{
        DatabaseExportConfig, EXPORT_CONTAINER_LABEL, PgDumpExporter, remove_export_leftovers,
    },
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SOURCE: &str = "sakala-smdbx-postgres";
const TARGET: &str = "sakala-smdbx-target";
const STORAGE: &str = "sakala-smdbx-rustfs";
const DEFAULT_POSTGRES_IMAGE: &str = "pgvector/pgvector:0.8.7-pg18-trixie@sha256:ab49524d18df7200b74ac9a475e1db6297fc1eb57da4c214c63d10ecc4b754fa";
const DEFAULT_RUSTFS_IMAGE: &str =
    "rustfs/rustfs:1.0.6@sha256:ee717072290bec9b11abfc0365f8310b00df1cd9b3639943edae47bdef05044a";
const READY_ATTEMPTS: usize = 90;

const DATABASE_A: &str = "p_exportaaaaaaaaaaa";
const ROLE_A: &str = "p_exportroleaaaaaaa";
const DATABASE_B: &str = "p_exportbbbbbbbbbbb";
const ROLE_B: &str = "p_exportrolebbbbbbb";

/// The rules of sakala-deployment's `install-databases.sh` that matter here,
/// in the same order.
const PG_HBA: &str = "\
local all postgres peer
local all all reject
host all postgres 127.0.0.1/32 scram-sha-256
host /^p_[a-z0-9]+$ /^x_[a-z0-9]+$ 127.0.0.1/32 scram-sha-256
host all all 127.0.0.1/32 reject
host all all 0.0.0.0/0 scram-sha-256
";

/// What a tenant can put in its database that makes a dump or a restore hard.
const SEED: &str = r#"
SET SESSION AUTHORIZATION p_exportroleaaaaaaa;
CREATE SCHEMA priv; CREATE SCHEMA "Aneh ""x"" skema";
CREATE TABLE public.items (id bigserial PRIMARY KEY, name citext, emb vector(3), h hstore);
INSERT INTO public.items (name, emb, h) SELECT 'n' || g, '[1,2,3]', 'a=>1' FROM generate_series(1, 20000) g;
CREATE INDEX ON public.items (name);
CREATE TABLE priv.secret (id int PRIMARY KEY, v text);
INSERT INTO priv.secret SELECT g, md5(g::text) FROM generate_series(1, 500) g;
ALTER TABLE priv.secret ENABLE ROW LEVEL SECURITY;
ALTER TABLE priv.secret FORCE ROW LEVEL SECURITY;
CREATE POLICY nobody ON priv.secret USING (false);
CREATE FUNCTION public.ok(t text) RETURNS boolean IMMUTABLE LANGUAGE plpgsql AS $$ BEGIN RETURN t IS NOT NULL; END $$;
CREATE TABLE "Aneh ""x"" skema"."tabel ; drop" (a text CHECK (public.ok(a)));
INSERT INTO "Aneh ""x"" skema"."tabel ; drop" VALUES ('it''s');
SELECT lo_from_bytea(0, decode(repeat('ab', 100000), 'hex')) > 0;
CREATE MATERIALIZED VIEW public.mv AS SELECT count(*) c FROM public.items;
CREATE TABLE public.berkas (id int PRIMARY KEY, isi bytea);
INSERT INTO public.berkas SELECT 1, decode(repeat(md5('x'), 1875000), 'hex');
ALTER DATABASE p_exportaaaaaaaaaaa SET role = 'p_exportroleaaaaaaa';
ALTER DATABASE p_exportaaaaaaaaaaa SET search_path = 'priv, nonexistent';
ALTER DATABASE p_exportaaaaaaaaaaa SET row_security = off;
ALTER DATABASE p_exportaaaaaaaaaaa CONNECTION LIMIT 0;
"#;

/// Everything the restored copy must repeat.
const CONTENTS: &str = r#"
SET search_path = public; SET row_security = on;
SELECT count(*), md5(string_agg(t::text, '|' ORDER BY id)) FROM public.items t;
SELECT last_value, is_called FROM public.items_id_seq;
SELECT count(*), md5(string_agg(v, '|' ORDER BY id)) FROM priv.secret;
SELECT a FROM "Aneh ""x"" skema"."tabel ; drop";
SELECT id, length(isi), md5(isi) FROM public.berkas;
SELECT c FROM public.mv;
SELECT md5(string_agg(data, ''::bytea ORDER BY loid, pageno)) FROM pg_largeobject;
SELECT relforcerowsecurity FROM pg_class WHERE relname = 'secret';
SELECT schemaname, tablename, indexname FROM pg_indexes WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1, 2, 3;
SELECT extname FROM pg_extension ORDER BY 1;
"#;

struct SilentReporter;

#[async_trait]
impl RuntimeReporter for SilentReporter {
    async fn event(&self, _event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    async fn log(&self, _log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }
}

struct Containers;

impl Drop for Containers {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["exec", STORAGE, "chmod", "-R", "a+rwX", "/data"])
            .output();
        for name in [SOURCE, TARGET, STORAGE] {
            remove(name);
        }
        for name in export_containers() {
            remove(&name);
        }
    }
}

fn remove(name: &str) {
    let _ = Command::new("docker")
        .args(["rm", "-f", "-v", name])
        .output();
}

/// Runs a command with `input` on stdin and returns stdout. Only `what` is
/// named on failure, because arguments can hold presigned URLs.
fn run(what: &str, command: &mut Command, input: &[u8]) -> Vec<u8> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("docker starts");
    let mut stdin = child.stdin.take().expect("stdin");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output().expect("docker runs");
    writer.join().expect("writer");
    assert!(
        output.status.success(),
        "{what} failed ({:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn text(output: Vec<u8>) -> String {
    String::from_utf8(output).expect("text").trim().to_owned()
}

fn random() -> String {
    Uuid::new_v4().simple().to_string()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("address")
        .port()
}

fn readable_file(path: PathBuf, contents: &str) -> String {
    std::fs::write(&path, contents).expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    path.display().to_string()
}

fn start_postgres(name: &str, port: u16, password: &str, hba: &str) {
    remove(name);
    let image = std::env::var("SAKALA_SMOKE_POSTGRES_IMAGE")
        .unwrap_or_else(|_| DEFAULT_POSTGRES_IMAGE.to_owned());
    run(
        "starting PostgreSQL",
        Command::new("docker")
            .args([
                "run",
                "-d",
                "--name",
                name,
                "--network=host",
                "--memory=512m",
            ])
            .args(["-e", "POSTGRES_PASSWORD", "-v"])
            .arg(format!("{hba}:/etc/pg_hba.conf:ro"))
            .arg(image)
            .args(["-c", "listen_addresses=127.0.0.1"])
            .args(["-c", "hba_file=/etc/pg_hba.conf", "-c"])
            .arg(format!("port={port}"))
            .env("POSTGRES_PASSWORD", password),
        b"",
    );
}

fn start_rustfs(directory: &Path, port: u16) {
    remove(STORAGE);
    let image = std::env::var("SAKALA_SMOKE_RUSTFS_IMAGE")
        .unwrap_or_else(|_| DEFAULT_RUSTFS_IMAGE.to_owned());
    let access = readable_file(directory.join("access-key"), &random());
    let secret = readable_file(directory.join("secret-key"), &random());
    let data = directory.join("data");
    std::fs::create_dir(&data).expect("data directory");
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o777)).expect("chmod");
    run(
        "starting RustFS",
        Command::new("docker")
            .args(["run", "-d", "--name", STORAGE, "--network=host"])
            .args(["--read-only", "--tmpfs", "/tmp:size=64m,mode=1777"])
            .args(["--cap-drop=ALL", "--security-opt=no-new-privileges"])
            .args(["--memory=384m", "--memory-swap=384m"])
            .args(["-e", "RUSTFS_VOLUMES=/data", "-e"])
            .arg(format!("RUSTFS_ADDRESS=127.0.0.1:{port}"))
            .args(["-e", "RUSTFS_CONSOLE_ENABLE=false"])
            .args([
                "-e",
                "RUSTFS_ACCESS_KEY_FILE=/run/secrets/rustfs-access-key",
            ])
            .args([
                "-e",
                "RUSTFS_SECRET_KEY_FILE=/run/secrets/rustfs-secret-key",
            ])
            .args([
                "-e",
                "RUSTFS_OBS_LOG_DIRECTORY=",
                "-e",
                "RC_CONFIG_DIR=/tmp/rc",
            ])
            .arg("-v")
            .arg(format!("{access}:/run/secrets/rustfs-access-key:ro"))
            .arg("-v")
            .arg(format!("{secret}:/run/secrets/rustfs-secret-key:ro"))
            .arg("-v")
            .arg(format!("{}:/data", data.display()))
            .arg(image),
        b"",
    );
}

fn wait_for(what: &str, arguments: &[&str]) {
    for _ in 0..READY_ATTEMPTS {
        let ready = Command::new("docker")
            .args(arguments)
            .output()
            .expect("docker runs")
            .status
            .success();
        if ready {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!("{what} did not become ready");
}

/// `psql` as the superuser, past the defaults a tenant set on its database.
fn psql(container: &str, port: u16, database: &str, statements: &str) -> String {
    text(run(
        "psql",
        Command::new("docker")
            .args(["exec", "-i", "-u", "postgres"])
            .args(["-e", "PGOPTIONS=-c role=none", container])
            .args(["psql", "-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1"])
            .args(["-p", &port.to_string(), "-d", database]),
        statements.as_bytes(),
    ))
}

/// `rc` as root in the RustFS container.
fn rc(arguments: &[&str]) -> String {
    text(run(
        "rc",
        Command::new("docker")
            .args(["exec", STORAGE, "sh", "-c"])
            .arg(r#"RC_HOST_sakala="http://$(cat /run/secrets/rustfs-access-key):$(cat /run/secrets/rustfs-secret-key)@$RUSTFS_ADDRESS" exec rc --no-color --no-progress "$@""#)
            .arg("rc")
            .args(arguments),
        b"",
    ))
}

fn object(expires_at: u64) -> String {
    format!("e{expires_at}-{}.dump", random())
}

fn presigned(key: &str, upload: bool) -> String {
    let target = format!("sakala/{DATABASE_EXPORTS_BUCKET}/{key}");
    let mut arguments = vec!["share", "--expire", "1h", "--json", &target];
    if upload {
        arguments.push("--upload");
    }
    let answer: Value = serde_json::from_str(&rc(&arguments)).expect("rc share");
    answer["url"].as_str().expect("url").to_owned()
}

fn stored_objects() -> String {
    rc(&[
        "ls",
        &format!("sakala/{DATABASE_EXPORTS_BUCKET}/"),
        "--json",
    ])
}

fn export_containers() -> Vec<String> {
    let output = Command::new("docker")
        .args(["ps", "-a", "--format", "{{.Names}}", "--filter"])
        .arg(format!("label={EXPORT_CONTAINER_LABEL}"))
        .output()
        .expect("docker runs");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The environment `docker inspect` shows to anyone who may ask Docker.
fn container_environment(name: &str) -> String {
    text(run(
        "docker inspect",
        Command::new("docker").args(["inspect", "--format", "{{json .Config.Env}}", name]),
        b"",
    ))
}

struct Lab {
    port: u16,
    dispatcher: Arc<CommandDispatcher>,
    exporter: Arc<PgDumpExporter>,
}

impl Lab {
    fn sql(&self, database: &str, statements: &str) -> String {
        psql(SOURCE, self.port, database, statements)
    }

    fn export_roles(&self) -> String {
        self.sql(
            "postgres",
            "SELECT rolname FROM pg_roles WHERE rolname ~ '^x_'",
        )
    }

    fn assert_nothing_left(&self) {
        assert_eq!(self.export_roles(), "", "export roles are left");
        assert_eq!(export_containers(), [""; 0], "export containers are left");
    }

    async fn dispatch(
        &self,
        command_type: CommandType,
        payload: Value,
        cancellation: CancellationToken,
    ) -> Result<Value, RuntimeExecutionError> {
        self.dispatcher
            .dispatch(
                &AgentCommand {
                    id: Uuid::new_v4(),
                    command_type,
                    status: CommandStatus::Claimed,
                    project_id: None,
                    deployment_id: None,
                    payload,
                },
                Arc::new(SilentReporter),
                cancellation,
            )
            .await
            .map(|CommandOutput { result }| result)
    }

    /// Exports database A to `key`.
    async fn export(
        &self,
        key: &str,
        file_bytes: u64,
        cancellation: CancellationToken,
    ) -> Result<Value, RuntimeExecutionError> {
        let result = self
            .dispatch(
                CommandType::ExportDatabase,
                export_payload(key, file_bytes),
                cancellation,
            )
            .await;
        if let Err(error) = &result {
            assert!(!error.to_string().contains("X-Amz"), "a URL in an error");
        }
        result
    }

    /// Exports database A in the background.
    fn spawn_export(
        &self,
    ) -> tokio::task::JoinHandle<Result<CommandOutput, RuntimeExecutionError>> {
        let dispatcher = Arc::clone(&self.dispatcher);
        let command = AgentCommand {
            id: Uuid::new_v4(),
            command_type: CommandType::ExportDatabase,
            status: CommandStatus::Claimed,
            project_id: None,
            deployment_id: None,
            payload: export_payload(&object(FAR_FUTURE), FILE_LIMIT),
        };
        tokio::spawn(async move {
            dispatcher
                .dispatch(&command, Arc::new(SilentReporter), CancellationToken::new())
                .await
        })
    }

    /// Holds a lock in database A that `pg_dump` waits for, until dropped.
    fn hold_a_table(&self) -> Holder {
        self.hold(DATABASE_A, "public.items", "ACCESS EXCLUSIVE")
    }

    /// Holds a lock on a table until dropped.
    fn hold(&self, database: &str, table: &str, mode: &str) -> Holder {
        let mut holder = Holder(
            Command::new("docker")
                .args(["exec", "-i", "-u", "postgres", SOURCE, "psql", "-X", "-q"])
                .args(["-p", &self.port.to_string(), "-d", database])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("psql starts"),
        );
        holder
            .0
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(format!("BEGIN; LOCK TABLE {table} IN {mode} MODE;\n").as_bytes())
            .expect("lock");
        let held = format!(
            "SELECT count(*) FROM pg_locks WHERE mode = '{}Lock' AND granted AND relation = '{table}'::regclass",
            mode.split(' ')
                .map(|word| format!("{}{}", &word[..1], word[1..].to_lowercase()))
                .collect::<String>()
        );
        for _ in 0..READY_ATTEMPTS {
            if self.sql(database, &held) == "1" {
                return holder;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!("the table was not locked");
    }

    /// The role of the export that is waiting for the held table.
    async fn waiting_role(&self) -> String {
        for _ in 0..READY_ATTEMPTS {
            let role = self.sql(
                "postgres",
                "SELECT usename FROM pg_stat_activity WHERE usename ~ '^x_' AND wait_event_type = 'Lock'",
            );
            if !role.is_empty() {
                return role;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("no export is waiting");
    }
}

struct Holder(std::process::Child);

impl Drop for Holder {
    fn drop(&mut self) {
        // End of input ends the session and its lock.
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

fn export_payload(key: &str, file_bytes: u64) -> Value {
    json!({
        "database": DATABASE_A,
        "role": ROLE_A,
        "upload_url": presigned(key, true),
        "limits": {
            "database_bytes": 1_u64 << 30,
            "file_bytes": file_bytes,
            "timeout_seconds": 600,
        },
    })
}

const FILE_LIMIT: u64 = 512 << 20;
const FAR_FUTURE: u64 = 4_000_000_000;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker with host networking, pgvector, and RustFS"]
async fn an_export_is_complete_restorable_and_leaves_nothing_behind() {
    let directory = tempfile::tempdir().expect("directory");
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    let hba = readable_file(directory.path().join("pg_hba.conf"), PG_HBA);
    let (port, target_port, storage_port) = (free_port(), free_port(), free_port());
    let password = random();
    let _containers = Containers;
    start_postgres(SOURCE, port, &password, &hba);
    let target_hba = readable_file(
        directory.path().join("target_hba.conf"),
        "local all postgres peer\nhost all all 127.0.0.1/32 scram-sha-256\n",
    );
    start_postgres(TARGET, target_port, &random(), &target_hba);
    start_rustfs(directory.path(), storage_port);
    // The entrypoint first runs a server on the socket only, so readiness is
    // asked over TCP.
    for (name, port) in [(SOURCE, port), (TARGET, target_port)] {
        wait_for(
            name,
            &[
                "exec",
                name,
                "pg_isready",
                "-q",
                "-h",
                "127.0.0.1",
                "-p",
                &port.to_string(),
            ],
        );
    }
    let health = format!("http://127.0.0.1:{storage_port}/health/ready");
    wait_for(STORAGE, &["exec", STORAGE, "curl", "-fsS", &health]);

    let admin = PostgresAdminConfig::parse(&SecretString::new(format!(
        "postgresql://postgres:{password}@127.0.0.1:{port}/postgres"
    )))
    .expect("admin DSN");
    let spool = directory.path().join("spool");
    let new_exporter = || {
        Arc::new(PgDumpExporter::new(DatabaseExportConfig {
            admin: admin.clone(),
            database_container: SOURCE.to_owned(),
            object_storage_container: STORAGE.to_owned(),
            public_endpoint: format!("http://127.0.0.1:{storage_port}"),
            spool_dir: spool.clone(),
            min_free_bytes: 0,
        }))
    };
    let exporter = new_exporter();
    let database_admin = Arc::new(PostgresDatabaseAdmin::new(admin.clone()));
    let lab = Lab {
        port,
        dispatcher: Arc::new(
            CommandDispatcher::new(Arc::new(NoopRuntimeExecutor))
                .with_database_admin(database_admin as Arc<dyn DatabaseAdmin>)
                .with_database_exporter(Arc::clone(&exporter) as Arc<dyn DatabaseExporter>),
        ),
        exporter,
    };

    // The node says why it cannot export until the bucket has a quota.
    let bucket = format!("sakala/{DATABASE_EXPORTS_BUCKET}");
    assert!(lab.exporter.unavailable_reason().await.is_some());
    rc(&["mb", &bucket]);
    let reason = lab.exporter.unavailable_reason().await.expect("no quota");
    assert!(reason.contains("has no quota"), "{reason}");
    rc(&["quota", "set", &bucket, "1536MiB"]);
    assert_eq!(lab.exporter.unavailable_reason().await, None);

    for (database, role) in [(DATABASE_A, ROLE_A), (DATABASE_B, ROLE_B)] {
        lab.dispatch(
            CommandType::CreateDatabase,
            json!({ "database": database, "role": role, "password": random() }),
            CancellationToken::new(),
        )
        .await
        .expect("create");
    }
    for extension in [
        "vector", "citext", "pg_trgm", "hstore", "pgcrypto", "unaccent",
    ] {
        lab.dispatch(
            CommandType::InstallDatabaseExtension,
            json!({ "database": DATABASE_A, "extension": extension }),
            CancellationToken::new(),
        )
        .await
        .expect("extension");
    }
    lab.sql(DATABASE_A, SEED);
    lab.dispatch(
        CommandType::LockDatabase,
        json!({ "database": DATABASE_A }),
        CancellationToken::new(),
    )
    .await
    .expect("lock");

    // 1. A locked database, hostile defaults, a 60 MB row.
    let key = object(FAR_FUTURE);
    let result = lab
        .export(&key, FILE_LIMIT, CancellationToken::new())
        .await
        .expect("export of a locked database");
    assert_eq!(result["object_key"], key);
    assert!(!result.to_string().contains("X-Amz"));
    lab.assert_nothing_left();
    let dump = reqwest::get(presigned(&key, false))
        .await
        .expect("download")
        .bytes()
        .await
        .expect("body");
    assert_eq!(result["size_bytes"], dump.len());
    let digest = run("sha256sum", &mut Command::new("sha256sum"), &dump);
    assert!(text(digest).starts_with(result["sha256"].as_str().expect("sha256")));
    println!("exported a locked database: {} bytes", dump.len());

    // 2. The guide's commands restore it as an ordinary role elsewhere.
    psql(
        TARGET,
        target_port,
        "postgres",
        "CREATE ROLE toko LOGIN PASSWORD 'toko'; CREATE DATABASE toko OWNER toko;",
    );
    // `vector` is the one extension that needs the target's admin.
    psql(TARGET, target_port, "toko", "CREATE EXTENSION vector");
    run(
        "copying the dump",
        Command::new("docker").args(["exec", "-i", TARGET, "sh", "-c", "cat > /tmp/toko.dump"]),
        &dump,
    );
    let restore = r#"set -e; cd /tmp
pg_restore -l toko.dump | grep -v 'COMMENT - EXTENSION' > isi.list
pg_restore --no-owner --no-acl --exit-on-error -L isi.list -d "$TUJUAN" toko.dump"#;
    run(
        "pg_restore as an ordinary role",
        Command::new("docker")
            .args(["exec", "-e", "TUJUAN", TARGET, "sh", "-c", restore])
            .env(
                "TUJUAN",
                format!("postgresql://toko:toko@127.0.0.1:{target_port}/toko"),
            ),
        b"",
    );
    assert_eq!(
        lab.sql(DATABASE_A, CONTENTS),
        psql(TARGET, target_port, "toko", CONTENTS),
        "the restored copy differs"
    );
    assert_eq!(
        psql(
            TARGET,
            target_port,
            "toko",
            "SELECT string_agg(DISTINCT tableowner, ',') FROM pg_tables WHERE schemaname IN ('public', 'priv')"
        ),
        "toko"
    );
    println!("restored as an ordinary role, contents identical");

    // 3. A foreign tenant grants to the export role in every way it can, and
    // puts defaults on its database that would stop a superuser's cleanup.
    let holder = lab.hold_a_table();
    let running = lab.spawn_export();
    let role = lab.waiting_role().await;
    // A sweep in the middle leaves the running export alone.
    lab.exporter.sweep().await;
    assert_eq!(lab.export_roles(), role);
    // One export at a time.
    let second = lab
        .export(&object(FAR_FUTURE), FILE_LIMIT, CancellationToken::new())
        .await
        .expect_err("busy");
    assert_eq!(second.code(), export_error_codes::BUSY);
    lab.sql(
        DATABASE_B,
        &format!(
            r#"SET SESSION AUTHORIZATION {ROLE_B};
CREATE TABLE public.umpan (id int);
GRANT ALL ON public.umpan TO {role};
GRANT ALL ON SCHEMA public TO {role};
ALTER DEFAULT PRIVILEGES GRANT ALL ON TABLES TO {role};
CREATE POLICY umpan ON public.umpan TO {role} USING (true);
GRANT ALL ON DATABASE {DATABASE_B} TO {role};
ALTER DATABASE {DATABASE_B} SET role = '{ROLE_B}';
ALTER DATABASE {DATABASE_B} SET default_transaction_read_only = on;"#
        ),
    );
    // Each of these alone ends or refuses every session that accepts it.
    let settings = [
        ("local_preload_libraries", "tidak_ada"),
        ("transaction_timeout", "1ms"),
        ("idle_session_timeout", "1ms"),
        ("idle_in_transaction_session_timeout", "1ms"),
        ("statement_timeout", "1ms"),
        ("lock_timeout", "1ms"),
    ];
    for (name, value) in settings {
        lab.sql(
            "postgres",
            &format!("SET ROLE {ROLE_B}; ALTER DATABASE {DATABASE_B} SET {name} = '{value}'"),
        );
    }
    // The password is not in what Docker shows about the container.
    let environment = container_environment(&export_containers()[0]);
    assert!(!environment.contains("PASSWORD"), "{environment}");
    drop(holder);
    running.await.expect("task").expect("export");
    lab.assert_nothing_left();
    for (name, _) in settings {
        lab.sql(
            "postgres",
            &format!("ALTER DATABASE {DATABASE_B} RESET {name}"),
        );
    }
    println!("a foreign tenant's grants and settings did not keep the role");

    // 3b. A foreign tenant holds a lock the cleanup needs, and closes its
    // database: the role stays, harmless, until a later sweep.
    let holder = lab.hold_a_table();
    let running = lab.spawn_export();
    let role = lab.waiting_role().await;
    lab.sql(
        DATABASE_B,
        &format!(
            "SET default_transaction_read_only = off; CREATE POLICY tahan ON public.umpan TO {role} USING (true);"
        ),
    );
    let foreign = lab.hold(DATABASE_B, "public.umpan", "ACCESS SHARE");
    lab.sql(
        "postgres",
        &format!("ALTER DATABASE {DATABASE_B} ALLOW_CONNECTIONS false"),
    );
    drop(holder);
    running.await.expect("task").expect("export");
    let state = format!(
        "SELECT rolcanlogin OR rolbypassrls OR EXISTS (SELECT 1 FROM pg_auth_members WHERE member = pg_roles.oid) FROM pg_roles WHERE rolname = '{role}'"
    );
    assert_eq!(lab.sql("postgres", &state), "f", "the held role is armed");
    lab.exporter.sweep().await;
    assert_eq!(lab.export_roles(), role, "the lock was not held");
    drop(foreign);
    lab.exporter.sweep().await;
    lab.assert_nothing_left();
    println!("a held lock and a closed database only delayed the cleanup");

    // 4. Cancelled in the middle.
    let holder = lab.hold_a_table();
    let cancellation = CancellationToken::new();
    let key = object(FAR_FUTURE);
    let (outcome, ()) = tokio::join!(lab.export(&key, FILE_LIMIT, cancellation.clone()), async {
        lab.waiting_role().await;
        cancellation.cancel();
    });
    assert_eq!(
        outcome.expect_err("cancelled").code(),
        export_error_codes::CANCELLED
    );
    lab.assert_nothing_left();
    assert!(!stored_objects().contains(&key));
    println!("a cancelled export left nothing");

    // 5. The agent dies in the middle: its tasks stop without any cleanup.
    let payload = export_payload(&object(FAR_FUTURE), FILE_LIMIT);
    let dying = new_exporter();
    let agent = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.spawn(async move {
            let payload = sakala_agent_protocol::ExportDatabasePayload::from_value(&payload)
                .expect("payload");
            let _ = dying.export(&payload, CancellationToken::new()).await;
        });
        runtime
    })
    .join()
    .expect("agent");
    let role = lab.waiting_role().await;
    agent.shutdown_background();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(lab.export_roles(), role, "the crash left its role");
    assert_eq!(export_containers().len(), 1, "the crash left its container");
    // Exports were turned off meanwhile: one cleanup at the start is enough.
    remove_export_leftovers(admin.clone()).await;
    lab.assert_nothing_left();
    println!("the next agent removed what a killed one left");

    // 6. A table that stays locked.
    let error = lab
        .export(&object(FAR_FUTURE), FILE_LIMIT, CancellationToken::new())
        .await
        .expect_err("locked table");
    assert_eq!(error.code(), export_error_codes::LOCK_TIMEOUT);
    drop(holder);
    lab.assert_nothing_left();

    // 7. A file above the limit.
    let key = object(FAR_FUTURE);
    let error = lab
        .export(&key, 1_000, CancellationToken::new())
        .await
        .expect_err("too large");
    assert_eq!(error.code(), export_error_codes::FILE_TOO_LARGE);
    lab.assert_nothing_left();
    assert!(!stored_objects().contains(&key));

    // 8. The sweep deletes expired files only.
    let expired = object(1_700_000_000);
    let kept = object(FAR_FUTURE);
    for key in [&expired, &kept] {
        let body = reqwest::Client::new()
            .put(presigned(key, true))
            .body("x")
            .send()
            .await
            .expect("upload");
        assert!(body.status().is_success(), "{}", body.status());
    }
    lab.exporter.sweep().await;
    let left = stored_objects();
    assert!(!left.contains(&expired));
    assert!(left.contains(&kept));
    println!("the sweep deleted the expired file only");
}
