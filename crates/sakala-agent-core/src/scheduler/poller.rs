use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::Arc,
};

use sakala_agent_protocol::{AgentCommand, CommandStatus, CommandType};
use tokio::{sync::watch, task::JoinSet, time::sleep};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{
    AgentConfig, NodeLifecycle, NodeLifecycleState,
    api::ApiClient,
    commands::CommandProcessor,
    ports::{DatabaseAdmin, DatabaseExporter, ObjectStorageAdmin, RuntimeExecutor, ValkeyAdmin},
    scheduler::metrics::SchedulerMetrics,
};

/// The managed resource roles of a node, each `None` unless the node has it.
#[derive(Clone, Default)]
pub struct ResourceAdmins {
    /// Managed PostgreSQL (`SAKALA_DATABASE_DRIVER`).
    pub database: Option<Arc<dyn DatabaseAdmin>>,
    /// Managed object storage (`SAKALA_OBJECT_STORAGE_DRIVER`).
    pub object_storage: Option<Arc<dyn ObjectStorageAdmin>>,
    /// Managed Valkey stores (`SAKALA_VALKEY_DRIVER`).
    pub valkey: Option<Arc<dyn ValkeyAdmin>>,
    /// Exports of managed databases (`SAKALA_DATABASE_EXPORTS_ENABLED`).
    pub database_exporter: Option<Arc<dyn DatabaseExporter>>,
}

pub async fn run(
    config: AgentConfig,
    client: Option<ApiClient>,
    runtime: Arc<dyn RuntimeExecutor>,
    node_lifecycle: Arc<NodeLifecycle>,
    metrics: Arc<SchedulerMetrics>,
    admins: ResourceAdmins,
    mut shutdown: watch::Receiver<bool>,
) {
    let handler = client.as_ref().map(|client| {
        let mut processor = CommandProcessor::with_node_lifecycle(
            client.clone(),
            runtime,
            config.command_timeout(),
            Arc::clone(&node_lifecycle),
        );
        if let Some(database_admin) = admins.database {
            processor = processor.with_database_admin(database_admin);
        }
        if let Some(object_storage_admin) = admins.object_storage {
            processor = processor.with_object_storage_admin(object_storage_admin);
        }
        if let Some(valkey_admin) = admins.valkey {
            processor = processor.with_valkey_admin(valkey_admin);
        }
        if let Some(exporter) = admins.database_exporter {
            processor = processor.with_database_exporter(exporter);
        }
        Arc::new(processor)
    });
    let mut executions = CommandExecutions::new(
        config.max_concurrent_commands,
        config.max_concurrent_jobs,
        Arc::clone(&metrics),
    )
    .with_reserved_wake_slots(config.reserved_wake_slots);

    'polling: loop {
        let panicked = executions.reap_completed();
        if let Some(client) = &client {
            // Nothing else will end these commands, so the deployment would hang
            // until its lease expires. Their runtime artifacts stay for orphan
            // detection to report.
            for command_id in panicked {
                if let Err(error) = client
                    .fail(
                        command_id,
                        "runtime_execution_failed",
                        "the agent stopped working on this command because of an internal error",
                    )
                    .await
                {
                    warn!(%command_id, %error, "could not report a command whose task panicked");
                }
            }
        }
        if node_lifecycle.state() == NodeLifecycleState::Draining && executions.len() == 0 {
            node_lifecycle.set(NodeLifecycleState::Drained);
            info!("node drain completed; workload command processing is paused");
        }

        if let (Some(client), Some(handler)) = (&client, &handler) {
            metrics.begin_poll();
            match client.poll_commands().await {
                Ok(poll) => {
                    // Before the commands: a full or draining node still has to
                    // be able to stop the work it is running.
                    executions.cancel_requested(&poll.cancel_requested);
                    for command in poll.data {
                        if command.status != CommandStatus::Pending {
                            warn!(
                                command_id = %command.id,
                                status = ?command.status,
                                "skipping command that is not pending"
                            );
                            continue;
                        }
                        if !node_lifecycle.accepts_workload_commands()
                            && !matches!(
                                command.command_type,
                                CommandType::DrainNode | CommandType::ResumeNode
                            )
                        {
                            debug!(
                                command_id = %command.id,
                                state = ?node_lifecycle.state(),
                                "leaving workload command pending while node is not active"
                            );
                            continue;
                        }

                        let command_id = command.id;
                        let project_id = command.project_id;
                        let work_command = command.clone();
                        let cancellation = CancellationToken::new();
                        if !executions.try_start(command, cancellation.clone(), {
                            let handler = Arc::clone(handler);
                            async move {
                                if let Err(error) = handler.process(&work_command, cancellation).await {
                                    warn!(command_id = %command_id, %error, "command execution failed");
                                }
                            }
                        }) {
                            metrics.command_deferred();
                            debug!(
                                command_id = %command_id,
                                project_id = ?project_id,
                                "command remains pending because the bounded scheduler is at capacity or its project is busy"
                            );
                        }
                    }
                }
                Err(error) => warn!(%error, "failed to poll control-plane commands"),
            }
        } else {
            info!(
                agent_id = %config.agent_id,
                runtime_network = %config.runtime_network,
                "local command poll tick; control-plane request skipped"
            );
        }

        tokio::select! {
            () = sleep(config.poll_interval()) => {}
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    info!(in_flight_commands = executions.len(), "cancelling in-flight commands during shutdown");
                    break 'polling;
                }
            }
        }
    }

    executions.cancel_and_wait(config.shutdown_grace()).await;
    info!("command poller stopped");
}

/// Bounds active command work without creating queued tasks. Commands that cannot
/// start remain pending in the control plane and will be considered again on a
/// later poll. A project may own at most one active command at a time, except
/// for job runs, which have a pool of their own and never hold the project.
/// A wake that finds every heavy slot taken may use a reserved wake slot; it
/// still holds its project like any other command.
struct CommandExecutions {
    heavy_limit: usize,
    lightweight_limit: usize,
    job_limit: usize,
    wake_limit: usize,
    active_heavy: usize,
    active_lightweight: usize,
    active_jobs: usize,
    active_wakes: usize,
    active_exports: usize,
    /// Running `DeployProject` commands, which build images.
    active_builds: usize,
    active_projects: HashSet<Uuid>,
    metrics: Arc<SchedulerMetrics>,
    task_metadata: HashMap<tokio::task::Id, TaskMetadata>,
    tasks: JoinSet<(Uuid, Option<Uuid>)>,
}

/// The slots a command takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pool {
    /// Builds, deploys, and lifecycle commands: `SAKALA_MAX_CONCURRENT_COMMANDS`.
    Heavy,
    /// Short checks that must not wait behind a build: one slot.
    Lightweight,
    /// `RunJob`: `SAKALA_MAX_CONCURRENT_JOBS`, outside the project's queue.
    Job,
    /// `WakeProject` once every heavy slot is taken:
    /// `SAKALA_RESERVED_WAKE_SLOTS`. A visitor waits on a wake, so it must not
    /// queue behind builds.
    Wake,
    /// `ExportDatabase`: one per node, outside the heavy slots so it takes none
    /// from builds, and started only while no build runs, because both need
    /// memory. A build that arrives later is not held back.
    Export,
}

impl Pool {
    fn of(command_type: CommandType) -> Self {
        if command_type == CommandType::RunJob {
            Self::Job
        } else if command_type == CommandType::ExportDatabase {
            Self::Export
        } else if is_lightweight(command_type) {
            Self::Lightweight
        } else {
            Self::Heavy
        }
    }
}

struct TaskMetadata {
    command_id: Uuid,
    /// The project this command holds while it runs; `None` for a job.
    project_id: Option<Uuid>,
    cancellation: CancellationToken,
    pool: Pool,
    builds: bool,
}

impl CommandExecutions {
    fn new(limit: usize, job_limit: usize, metrics: Arc<SchedulerMetrics>) -> Self {
        Self {
            heavy_limit: limit,
            lightweight_limit: 1,
            job_limit,
            wake_limit: 0,
            active_heavy: 0,
            active_lightweight: 0,
            active_jobs: 0,
            active_wakes: 0,
            active_exports: 0,
            active_builds: 0,
            active_projects: HashSet::new(),
            metrics,
            task_metadata: HashMap::new(),
            tasks: JoinSet::new(),
        }
    }

    /// Slots only a wake may use, once the heavy pool is full.
    fn with_reserved_wake_slots(mut self, slots: usize) -> Self {
        self.wake_limit = slots;
        self
    }

    fn active_in(&mut self, pool: Pool) -> &mut usize {
        match pool {
            Pool::Heavy => &mut self.active_heavy,
            Pool::Lightweight => &mut self.active_lightweight,
            Pool::Job => &mut self.active_jobs,
            Pool::Wake => &mut self.active_wakes,
            Pool::Export => &mut self.active_exports,
        }
    }

    const fn limit_of(&self, pool: Pool) -> usize {
        match pool {
            Pool::Heavy => self.heavy_limit,
            Pool::Lightweight => self.lightweight_limit,
            Pool::Job => self.job_limit,
            Pool::Wake => self.wake_limit,
            Pool::Export => 1,
        }
    }

    /// The pool `command_type` starts in now: its own, except that a wake
    /// takes a reserved wake slot while every heavy slot is in use.
    fn pool_for(&self, command_type: CommandType) -> Pool {
        let pool = Pool::of(command_type);
        if pool == Pool::Heavy
            && command_type == CommandType::WakeProject
            && self.active_heavy >= self.heavy_limit
        {
            Pool::Wake
        } else {
            pool
        }
    }

    fn len(&self) -> usize {
        self.tasks.len()
    }

    fn try_start<F>(
        &mut self,
        command: AgentCommand,
        cancellation: CancellationToken,
        work: F,
    ) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let command_id = command.id;
        let pool = self.pool_for(command.command_type);
        let builds = command.command_type == CommandType::DeployProject;
        // A job runs next to the project's own commands, so it holds no project.
        let project_id = command.project_id.filter(|_| pool != Pool::Job);
        let limit = self.limit_of(pool);
        // The same command is offered again until its claim lands, and a
        // command must never run twice at once.
        let already_running = self
            .task_metadata
            .values()
            .any(|task| task.command_id == command_id);
        if already_running
            || *self.active_in(pool) >= limit
            || (pool == Pool::Export && self.active_builds > 0)
            || project_id.is_some_and(|project_id| self.active_projects.contains(&project_id))
        {
            return false;
        }

        if let Some(project_id) = project_id {
            self.active_projects.insert(project_id);
        }
        *self.active_in(pool) += 1;
        self.active_builds += usize::from(builds);
        self.metrics.command_started();
        let task = self.tasks.spawn(async move {
            work.await;
            (command_id, project_id)
        });
        self.task_metadata.insert(
            task.id(),
            TaskMetadata {
                command_id,
                project_id,
                cancellation,
                pool,
                builds,
            },
        );
        true
    }

    /// The same ID is repeated on every poll until its command is terminal, and
    /// an ID this node is not running is ignored.
    fn cancel_requested(&self, command_ids: &[Uuid]) {
        for task in self.task_metadata.values() {
            if command_ids.contains(&task.command_id) && !task.cancellation.is_cancelled() {
                info!(command_id = %task.command_id, "control plane requested cancellation");
                task.cancellation.cancel();
            }
        }
    }

    /// Returns the commands whose task ended without reaching its terminal report.
    fn reap_completed(&mut self) -> Vec<Uuid> {
        let mut panicked = Vec::new();
        while let Some(result) = self.tasks.try_join_next() {
            match result {
                Ok((command_id, project_id)) => {
                    if let Some(project_id) = project_id {
                        self.active_projects.remove(&project_id);
                    }
                    self.release_task(command_id);
                }
                Err(error) => {
                    if let Some(task) = self.task_metadata.remove(&error.id()) {
                        panicked.push(task.command_id);
                        self.release_metadata(task);
                    }
                    warn!(%error, "command task terminated unexpectedly");
                }
            }
        }
        panicked
    }

    fn release_task(&mut self, command_id: Uuid) {
        let task_ids = self
            .task_metadata
            .iter()
            .filter_map(|(id, task)| (task.command_id == command_id).then_some(*id))
            .collect::<Vec<_>>();
        for id in task_ids {
            if let Some(task) = self.task_metadata.remove(&id) {
                self.release_metadata(task);
            }
        }
    }

    fn release_metadata(&mut self, task: TaskMetadata) {
        if let Some(project_id) = task.project_id {
            self.active_projects.remove(&project_id);
        }
        let active = self.active_in(task.pool);
        *active = active.saturating_sub(1);
        self.active_builds = self.active_builds.saturating_sub(usize::from(task.builds));
        self.metrics.command_finished();
    }

    async fn cancel_and_wait(&mut self, grace: std::time::Duration) {
        for task in self.task_metadata.values() {
            task.cancellation.cancel();
        }
        if tokio::time::timeout(grace, self.wait_for_tasks())
            .await
            .is_ok()
        {
            return;
        }
        warn!(
            grace_seconds = grace.as_secs(),
            "command cancellation grace period elapsed; aborting remaining tasks"
        );
        self.tasks.abort_all();
        self.wait_for_tasks().await;
    }

    async fn wait_for_tasks(&mut self) {
        while let Some(result) = self.tasks.join_next().await {
            match result {
                Ok((command_id, project_id)) => {
                    let _ = project_id;
                    self.release_task(command_id);
                }
                Err(error) => {
                    if let Some(task) = self.task_metadata.remove(&error.id()) {
                        self.release_metadata(task);
                    }
                    if !error.is_cancelled() {
                        warn!(%error, "command task terminated unexpectedly during shutdown");
                    }
                }
            }
        }
    }
}

fn is_lightweight(command_type: CommandType) -> bool {
    matches!(
        command_type,
        CommandType::InspectProject
            | CommandType::HealthCheck
            | CommandType::RefreshRoute
            | CommandType::DrainNode
            | CommandType::ResumeNode
    )
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use sakala_agent_protocol::{CommandStatus, CommandType};
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::CommandExecutions;
    use crate::scheduler::metrics::SchedulerMetrics;

    fn command(project_id: Option<Uuid>) -> sakala_agent_protocol::AgentCommand {
        command_with_type(project_id, CommandType::DeployProject)
    }

    fn command_with_type(
        project_id: Option<Uuid>,
        command_type: CommandType,
    ) -> sakala_agent_protocol::AgentCommand {
        sakala_agent_protocol::AgentCommand {
            id: Uuid::new_v4(),
            command_type,
            status: CommandStatus::Pending,
            project_id,
            deployment_id: None,
            payload: serde_json::Value::Null,
        }
    }

    #[tokio::test]
    async fn lightweight_work_uses_a_slot_separate_from_heavy_build_work() {
        let mut executions = CommandExecutions::new(1, 1, Arc::new(SchedulerMetrics::default()));
        let (release_build, wait_build) = oneshot::channel();
        let (release_health, wait_health) = oneshot::channel();

        assert!(executions.try_start(
            command(Some(Uuid::new_v4())),
            CancellationToken::new(),
            async move {
                let _ = wait_build.await;
            }
        ));
        assert!(executions.try_start(
            command_with_type(Some(Uuid::new_v4()), CommandType::HealthCheck),
            CancellationToken::new(),
            async move {
                let _ = wait_health.await;
            }
        ));
        assert_eq!(executions.len(), 2);
        release_build.send(()).expect("build should still run");
        release_health
            .send(())
            .expect("health check should still run");
        tokio::time::sleep(Duration::from_millis(10)).await;
        executions.reap_completed();
        assert_eq!(executions.len(), 0);
    }

    #[tokio::test]
    async fn an_export_waits_for_builds_takes_no_heavy_slot_and_runs_alone() {
        let mut executions = CommandExecutions::new(1, 1, Arc::new(SchedulerMetrics::default()));
        let export = || command_with_type(None, CommandType::ExportDatabase);
        let (release_build, wait_build) = oneshot::channel::<()>();
        assert!(executions.try_start(
            command(Some(Uuid::new_v4())),
            CancellationToken::new(),
            async move {
                let _ = wait_build.await;
            }
        ));
        assert!(!executions.try_start(export(), CancellationToken::new(), async {}));

        release_build.send(()).expect("build should still run");
        tokio::time::sleep(Duration::from_millis(10)).await;
        executions.reap_completed();
        let (_release_export, wait_export) = oneshot::channel::<()>();
        assert!(
            executions.try_start(export(), CancellationToken::new(), async move {
                let _ = wait_export.await;
            })
        );
        assert!(!executions.try_start(export(), CancellationToken::new(), async {}));
        // The only heavy slot is still free for a build.
        assert!(executions.try_start(
            command(Some(Uuid::new_v4())),
            CancellationToken::new(),
            async {}
        ));
    }

    #[tokio::test]
    async fn bounds_global_work_and_serializes_each_project() {
        let project_a = Uuid::new_v4();
        let project_b = Uuid::new_v4();
        let mut executions = CommandExecutions::new(2, 1, Arc::new(SchedulerMetrics::default()));
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let (release_a, wait_a) = oneshot::channel();
        let (release_b, wait_b) = oneshot::channel();

        assert!(executions.try_start(
            command(Some(project_a)),
            CancellationToken::new(),
            tracked(wait_a, Arc::clone(&active), Arc::clone(&maximum))
        ));
        assert!(
            !executions.try_start(command(Some(project_a)), CancellationToken::new(), async {})
        );
        assert!(executions.try_start(
            command(Some(project_b)),
            CancellationToken::new(),
            tracked(wait_b, Arc::clone(&active), Arc::clone(&maximum))
        ));
        assert!(!executions.try_start(command(None), CancellationToken::new(), async {}));

        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(maximum.load(Ordering::SeqCst), 2);
        release_a.send(()).expect("first command should still run");
        release_b.send(()).expect("second command should still run");
        tokio::time::sleep(Duration::from_millis(10)).await;
        executions.reap_completed();

        assert!(executions.try_start(command(Some(project_a)), CancellationToken::new(), async {}));
        assert_eq!(executions.len(), 1);
    }

    #[tokio::test]
    async fn graceful_shutdown_cancels_multiple_in_flight_commands() {
        let mut executions = CommandExecutions::new(2, 1, Arc::new(SchedulerMetrics::default()));
        let first_cancellation = CancellationToken::new();
        let second_cancellation = CancellationToken::new();

        for cancellation in [first_cancellation.clone(), second_cancellation.clone()] {
            let task_cancellation = cancellation.clone();
            assert!(executions.try_start(
                command(Some(Uuid::new_v4())),
                cancellation,
                async move { task_cancellation.cancelled().await }
            ));
        }

        executions.cancel_and_wait(Duration::from_secs(1)).await;

        assert!(first_cancellation.is_cancelled());
        assert!(second_cancellation.is_cancelled());
        assert_eq!(executions.len(), 0);
        assert!(executions.active_projects.is_empty());
    }

    #[tokio::test]
    async fn a_panicked_task_is_returned_so_its_command_can_be_failed() {
        let mut executions = CommandExecutions::new(
            1,
            1,
            Arc::new(crate::scheduler::metrics::SchedulerMetrics::default()),
        );
        let panicking = command(Some(Uuid::new_v4()));
        let command_id = panicking.id;
        assert!(
            executions.try_start(panicking, CancellationToken::new(), async {
                panic!("simulated reporting panic");
            })
        );

        let mut panicked = Vec::new();
        for _ in 0..100 {
            panicked = executions.reap_completed();
            if !panicked.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert_eq!(panicked, [command_id]);
        assert_eq!(executions.active_heavy, 0, "its slot is free again");
    }

    #[tokio::test]
    async fn cancel_requested_only_touches_the_listed_running_command() {
        let mut executions = CommandExecutions::new(
            2,
            1,
            Arc::new(crate::scheduler::metrics::SchedulerMetrics::default()),
        );
        let listed = command(Some(Uuid::new_v4()));
        let other = command(Some(Uuid::new_v4()));
        let listed_id = listed.id;
        let listed_token = CancellationToken::new();
        let other_token = CancellationToken::new();
        for (command, token) in [(listed, listed_token.clone()), (other, other_token.clone())] {
            assert!(executions.try_start(command, token.clone(), async move {
                token.cancelled().await;
            }));
        }

        executions.cancel_requested(&[]);
        executions.cancel_requested(&[Uuid::new_v4()]);
        assert!(!listed_token.is_cancelled());

        executions.cancel_requested(&[listed_id]);
        executions.cancel_requested(&[listed_id]);
        assert!(listed_token.is_cancelled());
        assert!(!other_token.is_cancelled());
        other_token.cancel();
        executions.wait_for_tasks().await;
    }

    #[tokio::test]
    async fn failed_task_releases_its_project_and_capacity() {
        let project_id = Uuid::new_v4();
        let mut executions = CommandExecutions::new(1, 1, Arc::new(SchedulerMetrics::default()));

        assert!(
            executions.try_start(command(Some(project_id)), CancellationToken::new(), async {
                panic!("simulated command task failure")
            })
        );

        tokio::task::yield_now().await;
        executions.reap_completed();

        assert!(
            executions.try_start(command(Some(project_id)), CancellationToken::new(), async {
            })
        );
    }

    #[tokio::test]
    async fn jobs_use_their_own_pool_and_never_hold_or_wait_for_their_project() {
        let project = Uuid::new_v4();
        let mut executions = CommandExecutions::new(1, 2, Arc::new(SchedulerMetrics::default()));
        let (release_deploy, wait_deploy) = oneshot::channel();
        let (release_jobs, wait_jobs) = tokio::sync::watch::channel(false);
        let job = |wait: tokio::sync::watch::Receiver<bool>| async move {
            let mut wait = wait;
            let _ = wait.wait_for(|released| *released).await;
        };

        assert!(executions.try_start(
            command(Some(project)),
            CancellationToken::new(),
            async move {
                let _ = wait_deploy.await;
            }
        ));
        // The deploy holds the only command slot and the project.
        assert!(!executions.try_start(
            command(Some(Uuid::new_v4())),
            CancellationToken::new(),
            async {}
        ));
        for _ in 0..2 {
            assert!(
                executions.try_start(
                    command_with_type(Some(project), CommandType::RunJob),
                    CancellationToken::new(),
                    job(wait_jobs.clone())
                ),
                "a job of the busy project still starts"
            );
        }
        assert!(
            !executions.try_start(
                command_with_type(Some(Uuid::new_v4()), CommandType::RunJob),
                CancellationToken::new(),
                async {}
            ),
            "the job pool is full"
        );
        assert_eq!(executions.active_jobs, 2);
        assert_eq!(executions.active_heavy, 1);

        release_deploy.send(()).expect("the deploy still runs");
        tokio::time::sleep(Duration::from_millis(10)).await;
        executions.reap_completed();
        assert!(
            executions.try_start(command(Some(project)), CancellationToken::new(), async {}),
            "running jobs never hold their project"
        );
        release_jobs.send(true).expect("the jobs still run");
        tokio::time::sleep(Duration::from_millis(10)).await;
        executions.reap_completed();
        assert_eq!(executions.active_jobs, 0);
        assert!(executions.active_projects.is_empty());
    }

    #[tokio::test]
    async fn a_command_offered_again_while_it_runs_is_not_started_twice() {
        let mut executions = CommandExecutions::new(2, 2, Arc::new(SchedulerMetrics::default()));
        let job = command_with_type(Some(Uuid::new_v4()), CommandType::RunJob);
        let token = CancellationToken::new();
        let running = token.clone();

        assert!(
            executions.try_start(job.clone(), token.clone(), async move {
                running.cancelled().await;
            })
        );
        assert!(!executions.try_start(job, CancellationToken::new(), async {}));
        assert_eq!(executions.len(), 1);
        token.cancel();
        executions.wait_for_tasks().await;
    }

    #[tokio::test]
    async fn a_wake_is_claimed_while_every_heavy_slot_runs_a_deploy() {
        let mut executions = CommandExecutions::new(4, 2, Arc::new(SchedulerMetrics::default()))
            .with_reserved_wake_slots(1);
        let builds = CancellationToken::new();
        let projects = (0..4).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
        for project in &projects {
            let builds = builds.clone();
            assert!(executions.try_start(
                command(Some(*project)),
                CancellationToken::new(),
                async move { builds.cancelled().await }
            ));
        }
        assert!(
            !executions.try_start(
                command(Some(Uuid::new_v4())),
                CancellationToken::new(),
                async {}
            ),
            "a fifth deploy waits"
        );
        // A project's own command still comes first: its wake waits for it.
        assert!(!executions.try_start(
            command_with_type(Some(projects[0]), CommandType::WakeProject),
            CancellationToken::new(),
            async {}
        ));

        let wake = CancellationToken::new();
        let waking = wake.clone();
        assert!(executions.try_start(
            command_with_type(Some(Uuid::new_v4()), CommandType::WakeProject),
            CancellationToken::new(),
            async move { waking.cancelled().await }
        ));
        assert_eq!((executions.active_heavy, executions.active_wakes), (4, 1));
        assert!(
            !executions.try_start(
                command_with_type(Some(Uuid::new_v4()), CommandType::WakeProject),
                CancellationToken::new(),
                async {}
            ),
            "the reserved slot is taken"
        );
        assert!(
            !executions.try_start(
                command(Some(Uuid::new_v4())),
                CancellationToken::new(),
                async {}
            ),
            "only a wake may use the reserved slot"
        );

        wake.cancel();
        builds.cancel();
        executions.wait_for_tasks().await;
        assert_eq!((executions.active_heavy, executions.active_wakes), (0, 0));
        assert!(executions.active_projects.is_empty());
    }

    #[tokio::test]
    async fn a_wake_uses_a_heavy_slot_while_one_is_free() {
        let mut executions = CommandExecutions::new(4, 2, Arc::new(SchedulerMetrics::default()))
            .with_reserved_wake_slots(1);
        let wake = CancellationToken::new();
        let waking = wake.clone();

        assert!(executions.try_start(
            command_with_type(Some(Uuid::new_v4()), CommandType::WakeProject),
            CancellationToken::new(),
            async move { waking.cancelled().await }
        ));
        assert_eq!((executions.active_heavy, executions.active_wakes), (1, 0));
        wake.cancel();
        executions.wait_for_tasks().await;
    }

    async fn tracked(
        release: oneshot::Receiver<()>,
        active: Arc<AtomicUsize>,
        maximum: Arc<AtomicUsize>,
    ) {
        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
        maximum.fetch_max(current, Ordering::SeqCst);
        let _ = release.await;
        active.fetch_sub(1, Ordering::SeqCst);
    }
}
