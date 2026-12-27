//! Output rendering for the `ign` bin — the ONLY home of human-mode output
//! (never in core; ARCHITECTURE.md layering invariant).
//!
//! Stream discipline: success renders to stdout in every mode; errors render
//! to stderr in every mode (human-readable by default; the JSON envelope
//! under `--json`/`--compact`) — no crossover. JSON strings come from
//! `ignition_core::output` (pretty or compact per the LOCKED precedence:
//! `--compact` implies `--json`).
//!
//! CORE-01 human path (research Pattern 4): EVERY human-mode render —
//! success AND error — begins with an active-profile header line
//! `[profile: NAME]` when a profile resolved; the header is omitted when
//! none did (a fresh install keeps the bare version line). JSON/compact
//! modes are untouched — the envelope's top-level `profile` field is their
//! mechanism.

use ignition_core::actions::apicall::ApiCallOutcome;
use ignition_core::actions::backup::{BackupDownloadResult, BackupRestoreResult};
use ignition_core::actions::connections::ConnectionsResult;
use ignition_core::actions::deploy_projects::git::{
    REASON_BACKUP_PROJECT_JSON_MISSING, REASON_GIT_CHANGED, REASON_GIT_SAVE_MISSING,
};
use ignition_core::actions::diagnostics::{BundleDownloadResult, BundleStatusWire};
use ignition_core::actions::eam::{
    EamDeleteResult, EamHistoryResult, EamLifecycleResult, EamModifyResult, EamTaskCreateResult,
    EamTaskDetailResult, EamTaskForceResult, EamTasksResult,
};
use ignition_core::actions::gan::GanStatusResult;
use ignition_core::actions::inspect::{MetricsResult, ModulesResult, StatusResult};
use ignition_core::actions::license::LicenseStatusResult;
use ignition_core::actions::lint::LintResult;
use ignition_core::actions::logs::{
    DownloadResult, LogPage, ResetResult, SetLevelResult, TailResult,
};
use ignition_core::actions::projects::{
    ExportDecodedResult, ExportResult, ImportResult, ProjectCopyResult, ProjectDeleteResult,
    ProjectDiffResult, ProjectRenameResult, ProjectSetResult, ProjectSyncResult, ProjectsResult,
};
use ignition_core::actions::redundancy::RedundancyStatusResult;
use ignition_core::actions::resources::{
    ResourceDeleteResult, ResourceGetResult, ResourcePutResult, ResourcesResult,
};
use ignition_core::actions::rig::{
    ModuleUninstallResult, RestoreResult, RigDownResult, RigLogsResult, RigResetResult,
    RigStatusResult, RigUpResult, SnapshotResult, TrialResetResult, TrialStatusResult,
};
use ignition_core::actions::script::ScriptRunResult;
use ignition_core::actions::sessions::{SessionsResult, TerminateResult};
use ignition_core::actions::tags::{
    BrowseRow, LossReport, TagBrowseFromExportResult, TagProvidersResult, TagsAlarmsAckResult,
    TagsAlarmsActiveResult, TagsAlarmsHistoryResult, TagsBrowseResult, TagsConfigGetResult,
    TagsExportResult, TagsHistoryQueryResult, TagsReadResult, TagsUdtDefResult, TagsUdtTypesResult,
    history_summary,
};
use ignition_core::actions::testing::TestingRunResult;
use ignition_core::actions::webdev::{WebdevDeployResult, WebdevStatusResult};
use ignition_core::actions::workspace::{
    CheckoutOutcome, PushOutcome, StatusKind, WorkspaceStatus,
};
use ignition_core::client::connections::{GatewayConnection, GatewayDevice};
use ignition_core::client::logs::LogEntry;
use ignition_core::client::query::ListEnvelope;
use ignition_core::error::CoreError;
use ignition_core::output::render_failure;
use ignition_core::rig::OrphanedModule;

use crate::ActionOutput;

/// The three render modes. Resolved exactly once, in `main`, by
/// [`RenderMode::resolve`] — the single precedence decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderMode {
    /// Default: human-readable lines/tables, rendered here (bin-only).
    Human,
    /// `--json`: pretty-printed envelope on stdout.
    PrettyJson,
    /// `--compact`: one-line envelope on stdout. Implies `--json`.
    CompactJson,
}

impl RenderMode {
    /// The LOCKED precedence (Pitfall 6): `--compact` implies `--json`.
    pub fn resolve(json: bool, compact: bool) -> Self {
        if compact {
            Self::CompactJson
        } else if json {
            Self::PrettyJson
        } else {
            Self::Human
        }
    }

    fn is_json(self) -> bool {
        matches!(self, Self::PrettyJson | Self::CompactJson)
    }
}

/// Success path — ALWAYS stdout.
pub fn render_ok(out: &ActionOutput, profile: Option<&str>, mode: RenderMode) {
    // The ONE sanctioned stdout exception: completions print the raw
    // script regardless of --json (shells source stdout; see completions.rs
    // and the README contract note). No profile header either — the script
    // must stay clean for sourcing.
    if let ActionOutput::Completions { shell } = out {
        print!("{}", crate::completions::completions(*shell));
        return;
    }
    // The SECOND sanctioned stdout exception: a completed tail already
    // streamed every entry to stdout as it arrived (human lines or
    // NDJSON — README §Streaming); there is nothing left to render.
    // The THIRD is its sibling: `rig logs` already streamed its raw
    // compose lines in EVERY mode (passthrough — same exception).
    if matches!(out, ActionOutput::LogsTail(_) | ActionOutput::RigLogs(_)) {
        return;
    }
    // The FOURTH sanctioned stdout exception: a stdout-mode export
    // (`tags export -o -`) prints its payload RAW in EVERY mode —
    // the payload IS the product (piping `tags export -o -` into
    // `tags import --file -` is the round-trip); no envelope, no
    // profile header (README §Streaming). 11-05: xml/csv ride `raw`
    // (the gateway/generator bytes VERBATIM — no re-encoding, no
    // added trailing newline); json keeps the pretty payload. Human
    // mode adds a one-line artifact summary plus the csv lossy
    // warnings on STDERR — never stdout (the pipe stays pure; json
    // mode reads the same findings from data.loss_report).
    if let ActionOutput::TagsExport(result) = out
        && result.stdout
    {
        let bytes = result
            .raw
            .as_deref()
            .or(result.payload.as_deref())
            .unwrap_or_default();
        print!("{bytes}");
        if mode == RenderMode::Human && result.format != "json" {
            eprintln!(
                "exported {} path(s) → stdout ({}, {} tag(s))",
                result.paths.len(),
                result.format,
                result.tag_count
            );
            if let Some(report) = &result.loss_report {
                render_csv_loss_warnings(report);
            }
        }
        return;
    }
    // `ign tui` prints NOTHING on success in every mode (LOCKED Phase 6
    // stdout decision): the cockpit owned the alternate screen and
    // restored it; there is no envelope, no summary line.
    #[cfg(feature = "tui")]
    if matches!(out, ActionOutput::TuiExited) {
        return;
    }
    match mode {
        RenderMode::Human => render_human(out, profile),
        RenderMode::PrettyJson => {
            let rendered = out.render_json(profile, false);
            println!("{rendered}");
        }
        RenderMode::CompactJson => {
            let rendered = out.render_json(profile, true);
            println!("{rendered}");
        }
    }
}

/// Error path — ALWAYS stderr. Human-readable message + hint by default; the
/// JSON envelope under `--json`/`--compact`. The human form leads with the
/// active-profile header when one resolved (CORE-01).
pub fn render_error(err: &CoreError, profile: Option<&str>, mode: RenderMode) {
    if mode.is_json() {
        let envelope = err.envelope(profile);
        let rendered = render_failure(&envelope, mode == RenderMode::CompactJson);
        eprintln!("{rendered}");
    } else {
        if let Some(name) = profile {
            eprintln!("[profile: {name}]");
        }
        eprintln!("error: {}", escape_error_text(&err.to_string()));
        if let Some(hint) = err.hint() {
            eprintln!("hint: {}", escape_error_text(&hint));
        }
    }
}

/// Human mode: active-profile header line first (CORE-01, Pattern 4), then
/// plain lines per command — always here, never in core.
fn render_human(out: &ActionOutput, profile: Option<&str>) {
    // `deploy plan` resolves no session: its envelope `profile` only names
    // the master node, and the documented first human line is the plan
    // summary, so the CORE-01 header is not printed for it.
    if let Some(name) = profile
        && !matches!(
            out,
            ActionOutput::DeployPlan(_) | ActionOutput::DeployPull(_)
        )
    {
        println!("[profile: {name}]");
    }
    match out {
        ActionOutput::Version(result) => {
            println!("ign {} (ignition-cli)", result.cli_version);
            if let Some(gateway) = &result.gateway {
                let edition = gateway.edition.as_deref().unwrap_or("unknown edition");
                println!("gateway {} ({edition})", gateway.ignition_version);
            }
            for warning in &result.warnings {
                println!("warning: {warning}");
            }
        }
        ActionOutput::Status(result) => render_status_human(result),
        ActionOutput::Modules(result) => render_modules_human(result),
        ActionOutput::Metrics(result) => render_metrics_human(result),
        ActionOutput::Sessions(result) => render_sessions_human(result),
        ActionOutput::SessionsTerminate(result) => render_terminate_human(result),
        ActionOutput::Connections(result) => render_connections_human(result),
        ActionOutput::LogsList(result) => render_logs_list_human(result),
        // Unreachable: render_ok intercepts LogsTail before mode
        // dispatch (the streaming exception — entries already printed).
        ActionOutput::LogsTail(result) => render_tail_human(result),
        ActionOutput::LogsDownload(result) => render_download_human(result),
        ActionOutput::LoggersList(result) => render_loggers_human(result),
        ActionOutput::LoggerSet(result) => render_set_level_human(result),
        ActionOutput::LoggerReset(result) => render_reset_human(result),
        ActionOutput::Restart(result) => render_restart_human(result),
        ActionOutput::RestartWait(result) => render_restart_wait_human(result),
        ActionOutput::Wait(result) => render_wait_human(result),
        ActionOutput::Doctor(result) => render_doctor_human(result),
        ActionOutput::Adopt(result) => render_adopt_human(result),
        ActionOutput::SessionLogin(result) => render_session_login_human(result),
        ActionOutput::E2eDoctor(result) => render_e2e_doctor_human(result),
        ActionOutput::E2eInit(result) => render_e2e_init_human(result),
        // Unreachable: render_ok intercepts Completions before mode
        // dispatch (the sanctioned stdout exception).
        ActionOutput::Completions { shell } => {
            print!("{}", crate::completions::completions(*shell));
        }
        ActionOutput::ProfileAdd(result) => {
            println!("added profile {} ({})", result.name, result.url);
            if result.active {
                println!("active profile set to {}", result.name);
            }
        }
        ActionOutput::ProfileList(result) => {
            for summary in &result.profiles {
                let label = summary.label.as_deref().unwrap_or(&summary.name);
                println!(
                    "{}  {}  {}  {}",
                    summary.name, label, summary.url, summary.auth_kind
                );
            }
        }
        ActionOutput::ProfileUse(result) => println!("active profile set to {}", result.active),
        ActionOutput::ProjectsList(result) => render_projects_list_human(result),
        ActionOutput::ProjectNew(result) => render_project_new_human(result),
        ActionOutput::ProjectCopy(result) => render_project_copy_human(result),
        ActionOutput::ProjectRename(result) => render_project_rename_human(result),
        ActionOutput::ProjectSet(result) => render_project_set_human(result),
        ActionOutput::ProjectDelete(result) => render_project_delete_human(result),
        ActionOutput::ProjectExport(result) => render_project_export_human(result),
        ActionOutput::ProjectExportDecoded(result) => render_project_export_decoded_human(result),
        ActionOutput::ProjectImport(result) => render_project_import_human(result),
        ActionOutput::ProjectDiff(result) => render_project_diff_human(result),
        ActionOutput::ProjectSync(result) => render_project_sync_human(result),
        ActionOutput::ResourcesList(result) => render_resources_list_human(result),
        ActionOutput::ResourceGet(result) => render_resource_get_human(result),
        ActionOutput::ResourcePut(result) => render_resource_put_human(result),
        ActionOutput::ResourceDelete(result) => render_resource_delete_human(result),
        ActionOutput::RigUp(result) => render_rig_up_human(result),
        ActionOutput::RigDown(result) => render_rig_down_human(result),
        ActionOutput::RigReset(result) => render_rig_reset_human(result),
        ActionOutput::RigStatus(result) => render_rig_status_human(result),
        // Unreachable: render_ok intercepts RigLogs before mode
        // dispatch (the third streaming exception — lines already
        // printed during execution).
        ActionOutput::RigLogs(result) => render_rig_logs_human(result),
        ActionOutput::RigSnapshot(result) => render_rig_snapshot_human(result),
        ActionOutput::RigRestore(result) => render_rig_restore_human(result),
        ActionOutput::RigModuleUninstall(result) => render_rig_module_uninstall_human(result),
        ActionOutput::BackupDownload(result) => render_backup_download_human(result),
        ActionOutput::BackupRestore(result) => render_backup_restore_human(result),
        ActionOutput::EamHistory(result) => render_eam_history_human(result),
        ActionOutput::EamTasks(result) => render_eam_tasks_human(result),
        ActionOutput::EamTaskDetail(result) => render_eam_task_detail_human(result),
        ActionOutput::EamTaskCreate(result) => render_eam_task_create_human(result),
        ActionOutput::EamTaskForce(result) => render_eam_task_force_human(result),
        ActionOutput::EamTaskLifecycle(result) => render_eam_task_lifecycle_human(result),
        ActionOutput::EamTaskModify(result) => render_eam_task_modify_human(result),
        ActionOutput::EamTaskDelete(result) => render_eam_task_delete_human(result),
        ActionOutput::ScriptRun(result) => render_script_run_human(result),
        ActionOutput::JvmSample(result) => render_jvm_sample_human(result),
        ActionOutput::JvmJfrStart(result) => render_jvm_jfr_start_human(result),
        ActionOutput::JvmJfrStatus(result) => render_jvm_jfr_status_human(result),
        ActionOutput::JvmJfrStop(result) => render_jvm_jfr_stop_human(result),
        ActionOutput::TestingRun(result) => render_testing_run_human(result),
        ActionOutput::TestingFrameworkInfo(result) => {
            println!("framework_version: {}", result.framework_version);
            println!("framework_hash:    {}", result.framework_hash);
            println!("files:             {}", result.files.len());
        }
        ActionOutput::Lint(result) => render_lint_human(result),
        ActionOutput::DeployRender(result) => render_deploy_render_human(result),
        ActionOutput::DeployPlan(result) => render_deploy_plan_human(result),
        ActionOutput::DeployPull(result) => render_deploy_pull_human(result),
        ActionOutput::DeployVerify(result) => render_deploy_verify_human(result),
        ActionOutput::DeployApply(result) => render_deploy_apply_human(result),
        ActionOutput::DeployRollback(result) => render_deploy_rollback_human(result),
        ActionOutput::DeployProjects(result) => render_deploy_projects_human(result),
        ActionOutput::DeployRehearsal(result) => render_deploy_rehearsal_human(result),
        ActionOutput::DeployRehearsalTarget(result) => {
            println!(
                "rehearsal target {} ({}) for env {}: gateway {} reports {} and redundancy role Independent; nothing was written",
                escape_control(&result.rehearsal_env),
                escape_control(&result.target_file),
                escape_control(&result.env),
                escape_control(&result.gateway),
                escape_control(&result.gateway_name),
            );
        }
        ActionOutput::ApiCall(result) => render_api_call_human(result),
        ActionOutput::LicenseStatus(result) => render_license_status_human(result),
        ActionOutput::RedundancyStatus(result) => render_redundancy_status_human(result),
        ActionOutput::GanStatus(result) => render_gan_status_human(result),
        ActionOutput::BundleGenerate(result) => {
            render_bundle_status_line("generation started", result)
        }
        ActionOutput::BundleStatus(result) => render_bundle_status_line("status", result),
        ActionOutput::BundleWait(result) => render_bundle_status_line("wait complete", result),
        ActionOutput::BundleDownload(result) => render_bundle_download_human(result),
        ActionOutput::RigTrialStatus(result) => render_trial_status_human(result),
        ActionOutput::RigTrialReset(result) => render_trial_reset_human(result),
        ActionOutput::WebdevDeploy(result) => render_webdev_deploy_human(result),
        ActionOutput::WebdevStatus(result) => render_webdev_status_human(result),
        ActionOutput::TagProviders(result) => render_tag_providers_human(result),
        ActionOutput::TagProviderCreate(result) => {
            println!("created tag provider {}", result.name);
        }
        ActionOutput::TagProviderDelete(result) => {
            println!("deleted tag provider {}", result.deleted);
        }
        ActionOutput::TagsBrowse(result) => render_tags_browse_human(result),
        ActionOutput::TagsBrowseFromExport(result) => render_tags_browse_from_export_human(result),
        ActionOutput::TagsRead(result) => render_tags_read_human(result),
        ActionOutput::TagsWrite(result) => {
            println!("wrote {}  quality: {}", result.path, result.quality);
        }
        ActionOutput::TagsConfigGet(result) => render_tags_config_get_human(result),
        ActionOutput::TagsConfigCreate(result) | ActionOutput::TagsConfigEdit(result) => {
            println!(
                "{} {}  quality: {}",
                result.operation, result.path, result.quality
            );
        }
        ActionOutput::TagsConfigDelete(result) => {
            println!("deleted {} tag config(s)", result.deleted);
        }
        ActionOutput::TagsUdtTypes(result) => render_tags_udt_types_human(result),
        ActionOutput::TagsUdtDef(result) => render_tags_udt_def_human(result),
        // Unreachable in practice (render_ok intercepts the
        // stdout-mode export before mode dispatch — the payload
        // already printed raw).
        ActionOutput::TagsExport(result) => render_tags_export_human(result),
        ActionOutput::TagsImport(result) => {
            println!(
                "imported {} tag(s) into {} ({})",
                result.imported, result.provider, result.collision_policy
            );
            // 11-05: a confirmed --yes import surfaces its scan
            // findings on STDERR (loss prose never touches stdout —
            // the stdout purity lock); json mode reads the same
            // findings from data.loss_report.
            if let Some(report) = &result.loss_report {
                for fact in &report.facts {
                    eprintln!("warning: [{}] {}", fact.code, fact.detail);
                }
            }
            // The server-side backstop (11-04): Bad_Failure/Error_*
            // QualityCode ELEMENTS ride the gateway answer — recording
            // them keeps the honest-failure posture; never silently
            // reported as success.
            for failure in &result.failed {
                eprintln!("warning: gateway reported: {failure}");
            }
        }
        ActionOutput::TagsAlarmsActive(result) => render_tags_alarms_active_human(result),
        ActionOutput::TagsAlarmsHistory(result) => render_tags_alarms_history_human(result),
        ActionOutput::TagsAlarmsAck(result) => render_tags_alarms_ack_human(result),
        ActionOutput::TagsHistoryQuery(result) => render_tags_history_query_human(result),
        ActionOutput::WorkspaceCheckout(result) => render_workspace_checkout_human(result),
        ActionOutput::WorkspaceStatus(result) => render_workspace_status_human(result),
        ActionOutput::WorkspacePush(result) => render_workspace_push_human(result),
        // Unreachable: render_ok intercepts TuiExited before mode
        // dispatch (the prints-nothing decision).
        #[cfg(feature = "tui")]
        ActionOutput::TuiExited => {}
    }
}

/// `ign workspace checkout` human lines (13-07): the outcome line
/// plus the decode note when the codec leg ran.
fn render_workspace_checkout_human(result: &CheckoutOutcome) {
    println!(
        "checked out {} members → {}",
        result.member_count,
        result.target.display()
    );
    if result.scripts_decoded {
        println!(
            "scripts decoded — *.py sidecars + scripts-manifest.json; an unedited \
             re-encode is byte-exact"
        );
    }
}

/// The push-relative STATE token for one status row (13-06's
/// [`StatusKind`] vocabulary, human form). Direction-bearing where
/// the direction matters: `deleted (local)` is push `--delete`
/// territory, `deleted (gateway)` is pull territory.
fn workspace_state_label(kind: &StatusKind) -> &'static str {
    match kind {
        StatusKind::Clean => "clean",
        StatusKind::LocalEdit => "local_edit",
        StatusKind::GatewayDrift => "gateway_drift",
        StatusKind::Conflict => "conflict",
        StatusKind::Added { local: false } => "added",
        StatusKind::Added { local: true } => "added (local)",
        StatusKind::Deleted { local: true } => "deleted (local)",
        StatusKind::Deleted { local: false } => "deleted (gateway)",
        StatusKind::Untracked => "untracked",
    }
}

/// `ign workspace status` human render (13-07): a stable two-column
/// PATH / STATE table (two-space join, the project-list table
/// convention), clean rows INCLUDED — agents diff full state — then
/// the four-counter summary line. Rows arrive from core in
/// deterministic order (manifest members sorted by gateway path,
/// then gateway-only additions, then untracked sorted) and render in
/// that order.
fn render_workspace_status_human(result: &WorkspaceStatus) {
    for row in &result.rows {
        println!("{}  {}", row.path, workspace_state_label(&row.kind));
    }
    let local_edits = result
        .rows
        .iter()
        .filter(|row| matches!(row.kind, StatusKind::LocalEdit))
        .count();
    let drift = result
        .rows
        .iter()
        .filter(|row| matches!(row.kind, StatusKind::GatewayDrift))
        .count();
    let conflicts = result
        .rows
        .iter()
        .filter(|row| matches!(row.kind, StatusKind::Conflict))
        .count();
    let untracked = result
        .rows
        .iter()
        .filter(|row| matches!(row.kind, StatusKind::Untracked))
        .count();
    println!(
        "{local_edits} local edits, {drift} gateway drift, {conflicts} conflicts, \
         {untracked} untracked"
    );
}

/// `ign workspace push` human render (13-07): the bookkeeping header
/// plus the wrote/deleted/skipped lists (only non-empty lists print
/// lines — a zero-write push stays one honest line).
fn render_workspace_push_human(result: &PushOutcome) {
    println!(
        "pushed {} — wrote {}, deleted {}, skipped {}",
        result.project,
        result.wrote.len(),
        result.deleted.len(),
        result.skipped.len()
    );
    for path in &result.wrote {
        println!("  wrote: {path}");
    }
    for path in &result.deleted {
        println!("  deleted: {path}");
    }
    for path in &result.skipped {
        println!("  skipped: {path}");
    }
}

/// `ign status` human lines: identity, state, platform, uptime,
/// cpu/mem/disk, license (incl. the trial countdown — the
/// research-recommended banner).
fn render_status_human(result: &StatusResult) {
    let gateway = &result.gateway;
    let name = gateway.name.as_deref().unwrap_or("gateway");
    let edition = gateway.edition.as_deref().unwrap_or("unknown edition");
    println!("{}  {}  {}", name, gateway.ignition_version, edition);
    println!("state: {}", result.state);

    let overview = &result.overview;
    // Platform: "Java <version> (<vendor>) on <os name> (<arch>)" from
    // whichever halves the gateway reported.
    let java = overview
        .java
        .as_ref()
        .map(|java| format!("Java {} ({})", java.version, java.vendor));
    let os = overview
        .os
        .as_ref()
        .map(|os| format!("on {} ({})", os.name, os.arch));
    match (java, os) {
        (Some(java), Some(os)) => println!("platform: {java} {os}"),
        (Some(java), None) => println!("platform: {java}"),
        (None, Some(os)) => println!("platform: {os}"),
        (None, None) => {}
    }

    println!("uptime: {}", humanize_duration_ms(overview.uptime_ms));

    // Overview cpu is a 0–1 FRACTION (documented at the model) — the
    // human line is percent; metrics' gauges row is already percent.
    let cpu = overview.cpu_fraction * 100.0;
    let memory = match overview.memory.as_slice() {
        [used, max] => format!("{}/{}", human_bytes(*used), human_bytes(*max)),
        _ => "-".to_string(),
    };
    let disk = overview
        .disk
        .as_ref()
        .map(|disk| format!("{}/{}", human_bytes(disk.used), human_bytes(disk.total)));
    match disk {
        Some(disk) => println!("cpu {cpu:.1}%  memory {memory}  disk {disk}"),
        None => println!("cpu {cpu:.1}%  memory {memory}"),
    }

    // License banner incl. the trial countdown; falls back to the
    // gateway-info license mode when overview carries no block.
    match &overview.license {
        Some(license) => match license.trial_remaining_s {
            Some(remaining_s) => println!(
                "license: {}, {} remaining",
                license.state,
                humanize_duration_ms(remaining_s * 1000)
            ),
            None => println!("license: {}", license.state),
        },
        None => {
            if let Some(license) = &gateway.license {
                println!("license: {}", license.mode);
            }
        }
    }
}

/// `ign modules` human rows: `id  name  version  state  licenseState`.
fn render_modules_human(result: &ModulesResult) {
    for module in &result.items {
        let state = module.state.as_deref().unwrap_or("-");
        let license = module.license_state.as_deref().unwrap_or("-");
        println!(
            "{}  {}  {}  {}  {}",
            module.id, module.name, module.version, state, license
        );
    }
    if result.items.is_empty() {
        let kind = if result.quarantined {
            "quarantined"
        } else {
            "healthy"
        };
        println!("(no {kind} modules)");
    }
}

/// `ign metrics` human lines: gauges row, threads row; `--history` adds
/// a first/last summary line per non-empty series.
fn render_metrics_human(result: &MetricsResult) {
    let gauges = &result.current;
    println!(
        "cpu {:.1}%  heap {}/{}",
        gauges.cpu,
        // f64 gauges (8.3.3 exponent form); whole byte counts cast
        // exact (≤2^53) — the datapoint.value precedent below.
        human_bytes(gauges.heap_memory as i64),
        human_bytes(gauges.max_memory as i64)
    );
    let threads = &result.threads;
    println!(
        "threads: {} running, {} waiting, {} timed-waiting, {} blocked",
        threads.running, threads.waiting, threads.timed_waiting, threads.blocked
    );
    if let Some(charts) = &result.history {
        // cpu datapoints are PERCENT; memory series are bytes.
        for (label, series, is_percent) in [
            ("cpu", &charts.cpu_datapoints, true),
            ("heap", &charts.heap_memory_datapoints, false),
            ("non-heap", &charts.non_heap_memory_datapoints, false),
        ] {
            if let Some(first) = series.first()
                && let Some(last) = series.last()
            {
                let fmt = |datapoint: &ignition_core::client::metrics::Datapoint| {
                    if is_percent {
                        format!("{:.1}% @ {}", datapoint.value, datapoint.timestamp)
                    } else {
                        format!(
                            "{} @ {}",
                            human_bytes(datapoint.value as i64),
                            datapoint.timestamp
                        )
                    }
                };
                println!("history {label}: first {}, last {}", fmt(first), fmt(last));
            }
        }
    }
}

/// `ign sessions` human lines: one section per family
/// (`designers (1)` / `perspective (2)` / `vision (0)`), a row per item
/// (`id  user/username  project  address  lastcomm`) — the webpage's
/// Sessions pages as terminal sections.
fn render_sessions_human(result: &SessionsResult) {
    println!("designers ({})", result.designers.len());
    for designer in &result.designers {
        println!(
            "{}  {}  {}  {}  {}",
            designer.id, designer.user, designer.project, designer.address, designer.lastcomm
        );
    }
    println!("perspective ({})", result.perspective.len());
    for session in &result.perspective {
        println!(
            "{}  {}  {}  {}  {}",
            session.id,
            session.username,
            session.project,
            session.client_address,
            session.last_comm
        );
    }
    println!("vision ({})", result.vision.len());
    for client in &result.vision {
        println!(
            "{}  {}  {}  {}  {}",
            client.id, client.user, client.project, client.address, client.lastcomm
        );
    }
}

/// `ign sessions terminate` human line.
fn render_terminate_human(result: &TerminateResult) {
    println!("terminated {} session {}", result.kind, result.id);
}

/// `ign connections` human lines: `database (N)` / `opc (N)` sections
/// with `name  enabled  healthchecks-as-reported` rows — healthchecks
/// render as compact JSON, verbatim (the shape is passthrough by
/// design; LOW-confidence populated detail). `--type device` appends a
/// `device (N)` section ([`render_devices_human`]).
fn render_connections_human(result: &ConnectionsResult) {
    println!("database ({})", result.database.len());
    for connection in &result.database {
        println!("{}", connection_line(connection));
    }
    println!("opc ({})", result.opc.len());
    for connection in &result.opc {
        println!("{}", connection_line(connection));
    }
    if let Some(devices) = &result.device {
        render_devices_human(devices);
    }
}

/// One database/OPC connection row. The name is gateway-supplied text, so
/// it goes through [`escape_control`] (an ESC byte in it must reach the
/// terminal as text); the healthchecks are compact JSON, which already
/// escapes control characters.
fn connection_line(connection: &GatewayConnection) -> String {
    format!(
        "{}  {}  {}",
        escape_control(&connection.name),
        connection.enabled,
        serde_json::to_string(&connection.healthchecks).unwrap_or_default()
    )
}

/// The cells of the `--type device` table, one row per device. Name,
/// driver and message are gateway-supplied text, so each goes through
/// [`escape_control`] BEFORE the column widths are measured: an ESC byte,
/// newline or carriage return in a device name cannot move the cursor,
/// recolour the screen or split a row, and the padding matches what is
/// printed. HEALTHY reads the `status` healthcheck: `true` / `false`, or
/// `unknown` when the gateway reported none — never healthy by default.
/// A missing driver or message shows `-`.
fn device_rows(devices: &[GatewayDevice]) -> Vec<Vec<String>> {
    devices
        .iter()
        .map(|device| {
            let health = device.health();
            vec![
                escape_control(&device.name),
                device
                    .driver
                    .as_deref()
                    .map_or_else(|| "-".to_string(), escape_control),
                device.enabled.to_string(),
                match health.healthy {
                    Some(healthy) => healthy.to_string(),
                    None => "unknown".to_string(),
                },
                health
                    .message
                    .map_or_else(|| "-".to_string(), escape_control),
            ]
        })
        .collect()
}

/// `ign connections --type device` human section: `device (N)` then an
/// aligned NAME / DRIVER / ENABLED / HEALTHY / MESSAGE table (no table
/// when there are no devices); see [`device_rows`] for the cells.
fn render_devices_human(devices: &[GatewayDevice]) {
    println!("device ({})", devices.len());
    if devices.is_empty() {
        return;
    }
    let columns: Vec<String> = ["NAME", "DRIVER", "ENABLED", "HEALTHY", "MESSAGE"]
        .into_iter()
        .map(String::from)
        .collect();
    render_aligned_columns(&columns, &device_rows(devices));
}

/// One log entry as a human line — the SAME format the list and the
/// live tail print: `ISO-UTC  LEVEL  logger  message`. Timestamps are
/// UTC (rendered from epoch ms; the raw epoch-ms value is always in
/// --json) — no timezone machinery, deterministic everywhere.
pub fn render_log_entry_line(entry: &LogEntry) -> String {
    format!(
        "{}  {:>5}  {}  {}",
        iso_utc(entry.timestamp),
        entry.level,
        entry.logger_name,
        entry.message
    )
}

/// `ign logs` human lines: one row per entry, newest first (the query
/// sorts desc); the total from metadata grounds the limit note.
fn render_logs_list_human(result: &LogPage) {
    for entry in &result.items {
        println!("{}", render_log_entry_line(entry));
    }
    if result.items.is_empty() {
        println!("(no matching log entries)");
    }
}

/// Unreachable-in-practice tail summary (render_ok intercepts the
/// streaming output; kept for match totality and future reuse).
fn render_tail_human(result: &TailResult) {
    println!("({} entries streamed)", result.streamed);
}

/// `ign logs download` human line.
fn render_download_human(result: &DownloadResult) {
    println!("wrote {} ({} bytes)", result.file, result.bytes);
}

/// `ign logs loggers` human rows: `name  level  context`.
fn render_loggers_human(result: &ListEnvelope<ignition_core::client::logs::LoggerInfo>) {
    for logger in &result.items {
        let level = logger.level.as_deref().unwrap_or("-");
        let context = if logger.context.is_null() {
            "-".to_string()
        } else {
            serde_json::to_string(&logger.context).unwrap_or_default()
        };
        println!("{}  {}  {}", logger.name, level, context);
    }
    if result.items.is_empty() {
        println!("(no matching loggers)");
    }
}

/// `ign logs loggers set` human line.
fn render_set_level_human(result: &SetLevelResult) {
    println!("set logger {} to {}", result.logger, result.level);
}

/// `ign logs loggers reset` human line.
fn render_reset_human(result: &ResetResult) {
    if result.reset {
        println!("reset all logger levels to defaults");
    }
}

/// `ign restart` human line (no --wait): the research-mandated
/// advisory — the gateway answers the POST immediately, then goes down
/// for ~1 min; steer toward `--wait`.
fn render_restart_human(_result: &ignition_core::actions::restart::RestartResult) {
    println!("restarting; gateway READY in ~1 min; consider `ign restart --wait`");
}

/// `ign restart --wait` human line: progress-free success (the wait
/// printed nothing while polling — StatusPing is polled, not
/// streamed).
fn render_restart_wait_human(result: &ignition_core::actions::restart::RestartWaitResult) {
    println!("gateway {} after {}s", result.state, result.elapsed_secs);
}

/// `ign wait <target>` human line: final state + elapsed.
fn render_wait_human(result: &ignition_core::actions::restart::WaitResult) {
    println!(
        "{} {} after {}s",
        result.target, result.state, result.elapsed_secs
    );
}

/// `ign doctor` human table: one row per check
/// (`name  STATUS  detail`, hint line under failures), then the count
/// summary. The doctor exits 0 whenever the table prints — failing
/// checks are the product (README-documented).
fn render_doctor_human(result: &ignition_core::actions::doctor::DoctorResult) {
    use ignition_core::actions::doctor::CheckStatus;
    let mut ok = 0;
    let mut warn = 0;
    let mut fail = 0;
    let mut skip = 0;
    for check in &result.checks {
        match check.status {
            CheckStatus::Ok => ok += 1,
            CheckStatus::Warn => warn += 1,
            CheckStatus::Fail => fail += 1,
            CheckStatus::Skip => skip += 1,
        }
        let status = match check.status {
            CheckStatus::Ok => "OK",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
            CheckStatus::Skip => "SKIP",
        };
        println!("{:<12}  {:<4}  {}", check.name, status, check.detail);
        if check.status == CheckStatus::Fail
            && let Some(hint) = &check.hint
        {
            println!("  hint: {hint}");
        }
    }
    let mut summary = format!(
        "{} checks: {ok} ok, {warn} warn, {fail} fail",
        result.checks.len()
    );
    if skip > 0 {
        summary.push_str(&format!(", {skip} skip"));
    }
    println!("{summary}");
}

/// `ign adopt` human table: the doctor's step-row format (name
/// STATUS detail, hints under), then the credential outcome — and,
/// ONLY on the env-var fallback (no keyring), the one-time
/// `name:key` print: the plaintext appears here and nowhere else,
/// ever (the deliberate exposure site; ADOPT-02).
fn render_adopt_human(result: &ignition_core::actions::adopt::AdoptResult) {
    use ignition_core::actions::doctor::CheckStatus;
    for step in &result.steps {
        let status = match step.status {
            CheckStatus::Ok => "OK",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
            CheckStatus::Skip => "SKIP",
        };
        println!("{:<12}  {:<4}  {}", step.name, status, step.detail);
        if let Some(hint) = &step.hint {
            println!("  hint: {hint}");
        }
    }
    match (&result.stored, &result.token) {
        (Some(how), _) => println!("credential: {how}"),
        (None, _) => println!("credential: unchanged (key pre-existed)"),
    }
    if let Some(token) = &result.token {
        // THE one-time exposure (env-fallback only): boxed loudly so
        // it is impossible to miss, and never repeated anywhere.
        println!();
        println!("API token (shown ONCE — store it now):");
        println!("  {token}");
    }
}

/// `ign e2e doctor` rows — the SAME column treatment as
/// `render_doctor_human`, deliberately: two doctors in one CLI that
/// print differently teach a user that the rows mean different things.
/// The one divergence is that every non-ok row shows its hint (the
/// gateway doctor shows hints on `fail` only), because four of the six
/// rows here can be `warn` with an actionable next step.
fn render_e2e_doctor_human(result: &ignition_core::actions::e2e::E2eDoctorResult) {
    use ignition_core::actions::doctor::CheckStatus;
    println!("scaffold    {}", result.dir);
    for check in &result.checks {
        let status = match check.status {
            CheckStatus::Ok => "OK",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
            CheckStatus::Skip => "SKIP",
        };
        println!("{:<14}  {:<4}  {}", check.name, status, check.detail);
        if check.status != CheckStatus::Ok
            && let Some(hint) = &check.hint
        {
            println!("  hint: {hint}");
        }
    }
}

/// `ign e2e init` — one line per member with its status, then one per
/// installer leg with its exit code.
fn render_e2e_init_human(result: &ignition_core::actions::e2e::E2eInitResult) {
    use ignition_core::actions::e2e::E2eFileStatus;
    println!("scaffold    {}", result.dir);
    for file in &result.files {
        let status = match file.status {
            E2eFileStatus::Written => "written",
            E2eFileStatus::Skipped => "skipped",
        };
        println!("{status:<10}  {}", file.path);
    }
    let leg = |name: &str, run: &Option<ignition_core::actions::e2e::E2eCommandRun>| {
        if let Some(run) = run {
            if run.ran {
                match run.exit_code {
                    Some(0) => println!("{name:<10}  ok"),
                    // A non-zero installer is DATA, not a failed verb:
                    // the scaffold is on disk and usable once the user
                    // fixes the network (or runs the command again).
                    Some(code) => {
                        println!("{name:<10}  exit {code} (the scaffold is still on disk)")
                    }
                    None => println!("{name:<10}  killed by a signal"),
                }
            } else {
                println!("{name:<10}  not run");
            }
        }
    };
    leg("npm", &result.npm_install);
    leg("browsers", &result.browsers);
    println!();
    println!("next: cd {} && npm test", result.dir);
}

/// The `ign session login` human lines (QUICK-tg4, D5).
///
/// A PURE function, not a pile of `println!`s, for exactly one reason:
/// this render is a security boundary (threat T-tg4-01). The verb's
/// product is a live gateway credential, and the human path must carry
/// the cookie NAME and the gateway URL while carrying neither the
/// cookie VALUE nor the CSRF token. `println!` output is unreadable to
/// a unit test; these lines are not — so the withholding is asserted
/// in CI rather than hoped for. (The `to_junit_xml`/`to_console`
/// precedent in `actions::testing`.)
pub(crate) fn session_login_human_lines(
    result: &ignition_core::actions::login::SessionLoginResult,
) -> Vec<String> {
    vec![
        format!("gateway     {}", result.gateway_url),
        format!("cookie      {}", result.cookie_name),
        "session     established (cookie value + CSRF token withheld)".to_string(),
        "".to_string(),
        "The session material — cookie value, CSRF token, and the Playwright".to_string(),
        "storageState document — is emitted only under --json:".to_string(),
        "  ign session login --json".to_string(),
    ]
}

fn render_session_login_human(result: &ignition_core::actions::login::SessionLoginResult) {
    for line in session_login_human_lines(result) {
        println!("{line}");
    }
}

/// `ign project list` human rows: `name  title  enabled  parent
/// inheritable` (absent title/parent/inheritable render as `-`) — the
/// webpage's project list as terminal rows.
fn render_projects_list_human(result: &ProjectsResult) {
    for project in &result.projects {
        let title = project.title.as_deref().unwrap_or("-");
        let parent = project.parent.as_deref().unwrap_or("-");
        let inheritable = match project.inheritable {
            Some(value) => value.to_string(),
            None => "-".to_string(),
        };
        println!(
            "{}  {}  {}  {}  {}",
            project.name, title, project.enabled, parent, inheritable
        );
    }
    if result.projects.is_empty() {
        println!("(no projects)");
    }
}

/// `ign project new` human line: the confirmation + the parent when
/// one was set.
fn render_project_new_human(result: &ignition_core::actions::projects::ProjectSummary) {
    match &result.parent {
        Some(parent) => println!("created {} (parent {})", result.name, parent),
        None => println!("created {}", result.name),
    }
}

/// `ign project copy` human line.
fn render_project_copy_human(result: &ProjectCopyResult) {
    println!("copied {} \u{2192} {}", result.from, result.project.name);
}

/// `ign project rename` human line.
fn render_project_rename_human(result: &ProjectRenameResult) {
    println!(
        "renamed {} \u{2192} {}",
        result.previous_name, result.project.name
    );
}

/// `ign project set` human line: which fields changed on which
/// project (the fields-touched list rides the result display-only).
fn render_project_set_human(result: &ProjectSetResult) {
    println!(
        "set {} on {}",
        result.fields.join(", "),
        result.project.name
    );
}

/// `ign project delete` human line.
fn render_project_delete_human(result: &ProjectDeleteResult) {
    println!("deleted {}", result.deleted);
}

/// `ign project export` human lines: the artifact line + the scope
/// summary — what the ZIP does and does not contain (roadmap
/// criterion 4, in prose form for humans; agents read the arrays).
fn render_project_export_human(result: &ExportResult) {
    println!(
        "exported {} \u{2192} {} ({} bytes)",
        result.project, result.file, result.bytes
    );
    println!(
        "scope: includes {} \u{b7} excludes {}",
        result.scope.includes.join("/"),
        result.scope.excludes.join("/")
    );
}

/// `ign project export --decode-scripts` human lines: the plan-locked
/// artifact line (members + decoded scripts + the directory), then
/// the scope summary (the shared export contract) — plus the editing
/// loop pointer (sidecars + manifest, re-import via --encode-scripts).
fn render_project_export_decoded_human(result: &ExportDecodedResult) {
    println!(
        "Exported {} members, {} scripts decoded to {}",
        result.members, result.scripts_decoded, result.dir
    );
    println!(
        "scope: includes {} \u{b7} excludes {}",
        result.scope.includes.join("/"),
        result.scope.excludes.join("/")
    );
    println!(
        "edit the <member>.<n>.py sidecars, then re-import with \
         `--encode-scripts --file {}`",
        result.dir
    );
}

/// `ign project import` human line: the byte count + the policy that
/// ran (scope rides the JSON data; humans saw it at export time).
fn render_project_import_human(result: &ImportResult) {
    println!(
        "imported {} ({} bytes, policy {})",
        result.name, result.bytes, result.collision_policy
    );
}

/// `ign project diff` human lines: the direction header (B
/// relative to A — the LOCKED semantics, stated on every render),
/// the `project.json` semantic-field deltas, the grouped
/// ADDED/REMOVED/CHANGED sections (one path per line; `same` members
/// ride the summary only), and the four-count summary line.
fn render_project_diff_human(result: &ProjectDiffResult) {
    use ignition_core::client::resources::MemberStatus;
    println!(
        "project {} · {} → {} · statuses are B-relative-to-A (scope {})",
        result.project, result.profile_a, result.profile_b, result.scope
    );
    if result.project_meta.is_empty() {
        println!("project.json: no title/enabled/parent differences");
    } else {
        for delta in &result.project_meta {
            println!("project.json {}: {} → {}", delta.field, delta.a, delta.b);
        }
    }
    for (word, status) in [
        ("ADDED", MemberStatus::Added),
        ("REMOVED", MemberStatus::Removed),
        ("CHANGED", MemberStatus::Changed),
    ] {
        let matching: Vec<&str> = result
            .entries
            .iter()
            .filter(|entry| entry.status == status)
            .map(|entry| entry.path.as_str())
            .collect();
        println!("{word} ({})", matching.len());
        for path in matching {
            println!("  {path}");
        }
    }
    println!(
        "{} same, {} added, {} removed, {} changed",
        result.summary.same, result.summary.added, result.summary.removed, result.summary.changed
    );
}

/// `ign project sync` human lines: the direction header (always A→B),
/// the promoted paths, and — only when any — the removed ones.
fn render_project_sync_human(result: &ProjectSyncResult) {
    println!(
        "synced {} resource(s) {} → {} · project {} (scope {})",
        result.synced.len(),
        result.profile_a,
        result.profile_b,
        result.project,
        result.scope
    );
    for path in &result.synced {
        println!("  + {path}");
    }
    if !result.removed.is_empty() {
        println!(
            "removed {} resource(s) on {}:",
            result.removed.len(),
            result.profile_b
        );
        for path in &result.removed {
            println!("  - {path}");
        }
    }
}

/// `ign resource list` human rows: one resource path per line — the
/// surgical loop's inventory (pathless entries render as `-`).
fn render_resources_list_human(result: &ResourcesResult) {
    for entry in &result.resources {
        println!("{}", entry.path.as_deref().unwrap_or("-"));
    }
    if result.resources.is_empty() {
        println!("(no resources)");
    }
}

/// `ign resource get` human output: pretty JSON when the sniff said
/// json, the raw text otherwise — ready to redirect into a file and
/// put back (the surgical edit loop).
fn render_resource_get_human(result: &ResourceGetResult) {
    if result.content_kind == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&result.content).unwrap_or_default()
        );
    } else {
        println!("{}", result.content.as_str().unwrap_or_default());
    }
}

/// `ign resource put` human line: the path + the sniffed kind that
/// rode the wire.
fn render_resource_put_human(result: &ResourcePutResult) {
    println!("put {} ({})", result.path, result.content_kind);
}

/// `ign resource delete` human line.
fn render_resource_delete_human(result: &ResourceDeleteResult) {
    println!("deleted {}", result.deleted);
}

/// Phase 19: one line per module `ign` provisioned last time that the
/// rig no longer declares, each naming the command that removes it. An
/// empty list yields NOTHING — a routine `rig up` stays quiet. `rig up`
/// only REPORTS (D-19-01); the command shown is the user's to run.
fn orphan_lines(orphans: &[OrphanedModule]) -> Vec<String> {
    orphans
        .iter()
        .map(|orphan| {
            format!(
                "orphaned module: {} ({}) is no longer declared but is still installed on \
                 the gateway — remove it with: {}",
                orphan.id, orphan.gateway_module_id, orphan.remove_with
            )
        })
        .collect()
}

fn render_orphaned_modules(orphans: &[OrphanedModule]) {
    for line in orphan_lines(orphans) {
        println!("{line}");
    }
}

/// `ign rig up` human line: the state-forward confirmation (RUNNING,
/// uncommissioned-with-wizard, or compose-wait-satisfied when no
/// gateway port was derivable); warnings follow as their own lines
/// (data-level, never stderr).
fn render_rig_up_human(result: &RigUpResult) {
    match result.state.as_str() {
        "uncommissioned" => {
            let url = result.gateway_url.as_deref().unwrap_or("<gateway>");
            println!(
                "rig {} up — uncommissioned (open {url}/welcome)",
                result.rig
            );
        }
        _ => match result.gateway_url.as_deref() {
            Some(url) => println!("rig {} up — gateway RUNNING ({url})", result.rig),
            None => println!("rig {} up — compose --wait satisfied", result.rig),
        },
    }
    for warning in &result.warnings {
        println!("warning: {warning}");
    }
    render_orphaned_modules(&result.orphaned_modules);
}

/// `ign rig down` human line.
fn render_rig_down_human(result: &RigDownResult) {
    println!("rig {} down", result.rig);
}

/// `ign rig reset` human lines: what the teardown removed (the volume
/// preview, reported as it acted), then the state-forward confirmation
/// — the fresh volume usually boots into the wizard (warnings carry
/// the URL).
fn render_rig_reset_human(result: &RigResetResult) {
    if result.removed_volumes.is_empty() {
        println!(
            "rig {} reset — no named volumes found to remove",
            result.rig
        );
    } else {
        println!("rig {} reset — removed volumes:", result.rig);
        for volume in &result.removed_volumes {
            println!("  - {volume}");
        }
    }
    match result.state.as_str() {
        "uncommissioned" => println!("gateway up — uncommissioned (fresh volume)"),
        _ => println!("gateway RUNNING"),
    }
    for warning in &result.warnings {
        println!("warning: {warning}");
    }
    render_orphaned_modules(&result.orphaned_modules);
}

/// `ign rig logs` human tail — unreachable (the lines already streamed
/// raw during execution; kept for match totality, the render_tail
/// precedent).
fn render_rig_logs_human(result: &RigLogsResult) {
    println!("({} lines streamed)", result.streamed);
}

/// `ign rig snapshot` human lines: the directory + gwbk size, the
/// exported projects, and the manifest — the composition at a glance.
fn render_rig_snapshot_human(result: &SnapshotResult) {
    println!(
        "snapshot {} — gwbk {} ({} bytes)",
        result.dir,
        human_bytes(result.gwbk_bytes as i64),
        result.gwbk_bytes
    );
    if result.projects.is_empty() {
        println!("projects: (none on the gateway)");
    } else {
        println!("projects:");
        for project in &result.projects {
            println!("  - {project}");
        }
    }
    println!("manifest: {}", result.manifest_path);
}

/// `ign rig restore` human lines: restored-from + the WITNESSED state,
/// then the warnings — the token-clobber warning (Pitfall 5) is
/// always first and must be VISIBLE to humans, not buried in data.
fn render_rig_restore_human(result: &RestoreResult) {
    println!(
        "restored from {} — gateway {}",
        result.restored_from, result.state
    );
    for warning in &result.warnings {
        println!("warning: {warning}");
    }
}

/// `ign rig module uninstall` human line: rig + registry id + the
/// gateway id that was removed — naming both is the point (Phase 19,
/// D-19-05: the two ids are never interchanged).
fn render_rig_module_uninstall_human(result: &ModuleUninstallResult) {
    println!(
        "rig {}: uninstalled module {} ({}) from the gateway",
        result.rig, result.module_id, result.gateway_module_id
    );
}

/// `ign backup download` human line — the file + the type that rode
/// the wire (07-02, BKUP-01).
fn render_backup_download_human(result: &BackupDownloadResult) {
    println!("Downloaded {} ({})", result.file, result.r#type);
}

/// `ign backup restore` human line — acceptance + the restart-block
/// honesty (the README owns the full window; humans get the one-liner
/// here, JSON stays the flat {restored: true}).
fn render_backup_restore_human(result: &BackupRestoreResult) {
    if result.restored {
        println!("Restored — the gateway restarts now (blocked for ~minutes)");
    }
}
/// `ign eam history` human table — the wire-faithful item rows:
/// taskName carries the forced marker, level/detail are DATA (a
/// Failed run is an exit-0 read — research Pitfall 3). Epoch-ms
/// times render ISO-UTC (the logs convention).
fn render_eam_history_human(result: &EamHistoryResult) {
    if result.items.is_empty() {
        println!("no EAM task history");
        return;
    }
    for item in &result.items {
        let start = iso_utc(item.task_start);
        let level = item.level.as_deref().unwrap_or("-");
        println!(
            "{}  {}  [{}]  target={}  {}",
            start,
            item.task_name,
            level,
            item.target.as_deref().unwrap_or("-"),
            item.detail.as_deref().unwrap_or("")
        );
    }
    println!("({} run(s))", result.count);
}

/// `ign eam tasks` human table — the agent-stable summary keys.
fn render_eam_tasks_human(result: &EamTasksResult) {
    if result.tasks.is_empty() {
        println!("no EAM task definitions");
        return;
    }
    for task in &result.tasks {
        println!(
            "{}  type={}  schedule={}  state={}",
            task.name,
            task.task_type.as_deref().unwrap_or("-"),
            task.schedule_mode.as_deref().unwrap_or("-"),
            task.current_state.as_deref().unwrap_or("-"),
        );
    }
}

/// `ign eam task new` human line — created + the composed
/// definition pretty-printed (the read-back of what rides the wire).
fn render_eam_task_create_human(result: &EamTaskCreateResult) {
    println!(
        "created {} ({} / {})",
        result.name, result.task_type, result.schedule_mode
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&result.definition).unwrap_or_default()
    );
}

/// `ign eam task force` human shape — dispatch acceptance + the
/// honest history read-back (a Failed level with GNET detail is the
/// truth of an unconfigured agent, printed as data).
fn render_eam_task_force_human(result: &EamTaskForceResult) {
    println!(
        "dispatched {} (owner {}) — run outcomes:",
        result.task, result.owner
    );
    match &result.history {
        Some(item) => {
            println!(
                "  [{}] {}",
                item.level.as_deref().unwrap_or("-"),
                item.detail.as_deref().unwrap_or("(no detail)")
            );
        }
        None => println!("  (no history entry visible yet)"),
    }
}

/// `ign eam task suspend|resume|cancel` human shape (10-04) — the
/// action word + the read-back proofs: the previous runtime state,
/// the persisted `config.profile.isSuspended` flag (lifecycle
/// persistence, Decision 1), and the cancel no-op honesty
/// (`fired: false` + the reason — a write we declined is reported,
/// never disguised).
fn render_eam_task_lifecycle_human(result: &EamLifecycleResult) {
    println!(
        "{} {}  previous-state: {}",
        result.action,
        result.task,
        result.previous_state.as_deref().unwrap_or("-")
    );
    if let Some(suspended) = result.config_suspended {
        println!("config.profile.isSuspended: {suspended}");
    }
    if let Some(pending) = &result.pending {
        println!(
            "pending remains: {}  canCancel: {}",
            if pending.task_state.is_empty() {
                "-"
            } else {
                &pending.task_state
            },
            pending.can_cancel
        );
    }
    if !result.fired {
        println!(
            "not fired: {}",
            result.reason.as_deref().unwrap_or("(no reason given)")
        );
    }
}

/// `ign eam task modify` human shape (10-04) — the targeted keys that
/// changed + the authoritative post-PUT signature (the NEXT mutation
/// must quote it; capture §6a). The full PUT body + read-back stay
/// JSON-mode data.
fn render_eam_task_modify_human(result: &EamModifyResult) {
    let changed = if result.changed.is_empty() {
        "(none)".to_string()
    } else {
        result.changed.join(", ")
    };
    println!("modified {}  changed: {changed}", result.task);
    let signature = result
        .put_outcome
        .as_ref()
        .and_then(|outcome| outcome.changes.first())
        .map(|change| change.new_signature.as_deref().unwrap_or("-"));
    println!("new signature: {}", signature.unwrap_or("-"));
}

/// `ign eam task delete` human shape (10-04) — landed (or honestly
/// not) + the affected-resource names the gateway reported.
fn render_eam_task_delete_human(result: &EamDeleteResult) {
    if result.deleted {
        let affected = if result.affected.is_empty() {
            "(none reported)".to_string()
        } else {
            result.affected.join(", ")
        };
        println!("deleted {}  affected: {affected}", result.task);
    } else {
        println!("delete did NOT land for {}", result.task);
    }
}

/// `ign script run` human shape — the stdout block VERBATIM (the
/// route captured exactly what the script printed), then the value
/// and the route-measured wall time (the plan's three-part render:
/// `ign lint` human lines (07-04, INTR-02): the doctor-posture
/// summary — issue count + child exit, the parsed report's summary
/// object (compact), then the child's stderr diagnostics passthrough
/// (preview). JSON mode carries the full shape.
/// `ign deploy render` human form: the summary and digest on stdout,
/// each warning on stderr.
fn render_deploy_render_human(result: &ignition_core::actions::deploy::DeployRenderResult) {
    println!(
        "rendered gateways/{} for env {} (mode {}): {} files, {} bytes",
        result.gateway, result.env, result.mode, result.files, result.bytes
    );
    println!("render_sha256 {}", result.render_sha256);
    if let Some(out) = &result.out {
        println!("wrote {} files to {}", result.files, out);
    }
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
}

/// `ign deploy plan` human form: a summary line, one line per unit that is
/// not `same`, then the plan digest. Paths and hashes only; no file bytes.
fn render_deploy_plan_human(result: &ignition_core::actions::deploy::DeployPlanResult) {
    let summary = &result.summary;
    println!(
        "plan {} ({}, mode {}) via {}: {} added, {} changed, {} removed, {} same, {} unmanaged",
        result.gateway,
        result.env,
        result.mode,
        result.transport,
        summary.added,
        summary.changed,
        summary.removed,
        summary.same,
        summary.unmanaged
    );
    for entry in &result.entries {
        if entry.status == ignition_core::deploy::plan::PlanStatus::Same {
            continue;
        }
        let mut line = format!(
            "{} {} core={} live_in={}",
            entry.status.word(),
            entry.key,
            entry.core.word(),
            entry.live_in.join(",")
        );
        if let Some(reason) = &entry.destructive_reason {
            line.push_str(&format!(" destructive={reason}"));
        }
        if entry.lockout_risk {
            line.push_str(" lockout_risk");
        }
        if entry.drift == Some(true) {
            line.push_str(" drift");
        }
        println!("{line}");
        if let Some(diff) = &entry.diff {
            for text in diff.lines() {
                println!("  {text}");
            }
        }
    }
    for unit in &result.unreadable {
        println!(
            "unreadable {} live_in={} declared={} in_ledger={} longest={}",
            unit.key,
            unit.live_in.join(","),
            unit.declared,
            unit.in_ledger,
            unit.longest
        );
    }
    for path in &result.delete_set.files {
        println!("delete {path}");
    }
    println!("plan_sha256 {}", result.plan_sha256);
    eprint_excluded_tag_providers(&result.excluded_tag_providers);
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
}

/// The one human-mode stderr line naming the excluded tag providers of
/// `deploy pull`, `plan`, `verify` and `apply` (never printed under
/// `--json`, where `data.excluded_tag_providers` carries them).
fn eprint_excluded_tag_providers(excluded: &[String]) {
    eprintln!("excluded tag providers: {}", excluded.join(", "));
}

/// `ign deploy pull` human form: a summary line, one line per skipped unit
/// or type with its reason, then the digest of the render of the pulled tree.
/// Paths and reasons only; no file bytes.
fn render_deploy_pull_human(result: &ignition_core::actions::deploy::DeployPullResult) {
    println!(
        "pulled {} files into {}/ from nodes.master via {} ({} skipped, manifest {})",
        result.files_written,
        result.out,
        result.transport,
        result.skipped.len(),
        result.manifest
    );
    for skipped in &result.skipped {
        println!("skipped {}: {}", skipped.path, skipped.reason);
    }
    println!("render_sha256 {}", result.render_sha256);
    eprint_excluded_tag_providers(&result.excluded_tag_providers);
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
}

/// `ign deploy verify` human form: the verdict line, one line per check in the
/// fixed order, then one indented line per finding. Keys, paths, codes,
/// timestamps and logger names only; the engine keeps log text, tag values and
/// file bytes out of every finding (SC-5). Warnings go to stderr.
fn render_deploy_verify_human(result: &ignition_core::actions::deploy::DeployVerifyResult) {
    println!(
        "verify {} ({}, mode {}): {}",
        result.gateway,
        result.env,
        result.mode,
        if result.ok { "PASS" } else { "FAIL" }
    );
    for check in &result.checks {
        println!(
            "{}: {} {}",
            check.id.word(),
            check.status.word(),
            check.detail
        );
        for finding in &check.findings {
            println!(
                "  {} {} {}{}",
                finding.code,
                finding.subject,
                finding.detail,
                warn_suffix(finding)
            );
        }
    }
    if let Some(backup) = &result.backup {
        render_backup_report_human(backup);
    }
    if let Some(secrets) = &result.secrets {
        render_secret_names_human(secrets);
    }
    eprint_excluded_tag_providers(&result.excluded_tag_providers);
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
}

/// The secret-name lines of `ign deploy verify --node` (V7): one verdict line
/// per node, then the missing `provider/name` pairs and the providers that
/// cannot list their names. Names only, never a value; control characters in
/// a name are dropped so a hostile name cannot rewrite the terminal.
fn render_secret_names_human(secrets: &ignition_core::deploy::pair::SecretNamesReport) {
    let clean = |text: &str| text.chars().filter(|c| !c.is_control()).collect::<String>();
    for node in &secrets.nodes {
        println!(
            "secrets on {}: {} ({} providers)",
            node.node,
            node.status.word(),
            node.providers_checked
        );
        for missing in &node.missing {
            println!(
                "  missing: {}/{}",
                clean(&missing.provider),
                clean(&missing.name)
            );
        }
        for provider in &node.unverifiable {
            println!("  unverifiable: {}", clean(provider));
        }
    }
}

/// `text` with every control character written out as an escape (`\u{1b}`),
/// so a name taken from a repo or a gateway cannot move the cursor, recolour
/// the screen or rewrite earlier output when it reaches a terminal. Anything
/// else passes through unchanged. The JSON output already escapes control
/// characters.
fn escape_control(text: &str) -> String {
    escape_control_keeping(text, |_| false)
}

/// [`escape_control`], except the control characters `keep` accepts.
fn escape_control_keeping(text: &str, keep: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() && !keep(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// A human error line: control characters other than the newline are written
/// out. Error messages name repo paths (a refused symlink, a bad file), and a
/// path may hold an escape sequence.
fn escape_error_text(text: &str) -> String {
    escape_control_keeping(text, |c| c == '\n')
}

/// The release drift line of the human form; the paths are in the JSON data.
fn release_drift_line(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
) -> String {
    use ignition_core::deploy::release_drift::DriftStatus;
    let drift = &result.release_drift;
    let reason = escape_control(drift.reason.as_deref().unwrap_or("unknown"));
    let line = match drift.status {
        DriftStatus::None => "release drift: none".to_string(),
        DriftStatus::Found => format!(
            "release drift: {} file(s), {} tag(s) differ from {} and {}",
            drift.files_count,
            drift.tags_count,
            escape_control(drift.previous_release.as_deref().unwrap_or("none")),
            escape_control(&result.release)
        ),
        DriftStatus::NotChecked => return format!("release drift: not checked ({reason})"),
    };
    // Only the owned tags were compared; the git gates have the files.
    if drift.reason.is_some() {
        format!("{line} (project files: {reason})")
    } else {
        line
    }
}

/// The lines of the `ign deploy projects --check` human form. Every name that
/// comes from the repo (project, environment, gateway, excluded paths) or from
/// the live export (removed paths) goes through [`escape_control`]; so does
/// the parent, which the repo's `project.json` names.
fn deploy_projects_human_lines(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
) -> Vec<String> {
    use ignition_core::actions::deploy_projects::ProjectOutcome;
    use ignition_core::deploy::projects::ProjectAction;
    let mut lines = vec![format!(
        "project {} on {} (env {}, release {})",
        escape_control(&result.project),
        escape_control(&result.gateway),
        escape_control(&result.env),
        escape_control(&result.release)
    )];
    lines.push(format!(
        "release: {} (last deployed by this tool: {})",
        escape_control(&result.release),
        result
            .previous_release
            .as_deref()
            .map_or_else(|| "none".to_string(), escape_control)
    ));
    let change = if result.would_change {
        "would change"
    } else {
        "no change"
    };
    if result.check {
        lines.push(match result.action {
            ProjectAction::Create => format!("check: create ({change})"),
            ProjectAction::Skip => format!("check: skip ({change})"),
            ProjectAction::Import => format!("check: import ({change})"),
            // K14: the project already is the artifact; only the record moves.
            ProjectAction::Record => {
                "check: record the release only (no project change)".to_string()
            }
        });
    } else {
        // A deploy: what happened, then where its files are. The run id and
        // directory come from the library, the outcome word is a fixed one.
        if result.outcome == ProjectOutcome::GitRestoreFailed {
            lines.push(git_restore_failed_line(result));
        } else {
            lines.push(format!(
                "outcome: {}{}",
                result.outcome.as_str(),
                if result.ok { "" } else { " (NOT verified)" }
            ));
        }
        match (&result.run_id, &result.run_dir) {
            (Some(id), Some(dir)) => {
                lines.push(format!("run {}", escape_control(id)));
                lines.push(format!("run directory {}", escape_control(dir)));
            }
            _ => lines.push("run none (nothing was written)".to_string()),
        }
        if result.run_id.is_some() {
            lines.push(format!(
                "release record: {}",
                if result.record_written {
                    "written"
                } else {
                    "not written"
                }
            ));
        }
        // The rolled-back verdicts (26-11): restored and verified, nothing
        // to run. The detail is in the owned-tags block.
        let rolled_back = matches!(
            result.outcome,
            ProjectOutcome::TagsRolledBack | ProjectOutcome::RolledBack
        );
        if let Some(slug) = result.slug.as_ref().filter(|_| rolled_back) {
            lines.push(format!(
                "verdict: {}: the run failed after its first tag write and was rolled back \
                 automatically: {} restored and verified; no release or tag record was written",
                escape_control(slug),
                if result.outcome == ProjectOutcome::RolledBack {
                    "the tags and the project were"
                } else {
                    "the tags were (the project was not imported)"
                }
            ));
        }
        // The unverified verdict (V6, K11): the slug, what was and was not
        // done, and the command the operator may run. Nothing is restored
        // automatically. The command holds the project name and a run path,
        // both from the repo, so it is escaped like every other name.
        // The backup verdict (26-13): the master is applied, verified and
        // recorded; only the backup is unproven, and nothing was undone.
        let unsynced = result.outcome == ProjectOutcome::AppliedBackupUnsynced;
        if let Some(slug) = result.slug.as_ref().filter(|_| unsynced) {
            let reason = result
                .tags
                .as_ref()
                .and_then(|tags| tags.backup.as_ref())
                .and_then(|backup| backup.reason)
                .map_or("unknown", |reason| reason.as_str());
            lines.push(format!(
                "verdict: {}: the tags and the project are applied, verified and recorded on \
                 the master, and the backup did not prove it holds the owned tags ({reason}); \
                 nothing was rolled back",
                escape_control(slug)
            ));
        }
        // The git verdict (27-12, D-09): the project was deployed, verified
        // and recorded; only the gateway repository was not handed over.
        let git_failed = result.outcome == ProjectOutcome::GitRestoreFailed;
        if let Some(slug) = result.slug.as_ref().filter(|_| git_failed) {
            let (manifest, repository, changed, missing) = git_failure_kinds(result);
            if manifest {
                // 27-37: the repository is not the problem. The backup lost
                // the project's manifest file, so no `.git` instruction.
                lines.push(format!(
                    "verdict: {}: the project was deployed, read back equal and recorded on the \
                     master; the backup's project.json is missing, so the backup will lose the \
                     project on its next restart; ign does not repair this (a git module and \
                     redundancy defect): put project.json back on the backup before it restarts",
                    escape_control(slug)
                ));
            }
            if changed {
                // 27-45: a file of `.git` changed while the run wrote it. The
                // repository is the other writer's, with the writes before it
                // in place; the saved copy must not be put over it unchecked.
                lines.push(format!(
                    "verdict: {}: the project was deployed, read back equal and recorded; a file \
                     of the gateway's .git changed while ign was writing it (git_changed), so the \
                     writes before it, the index first, are in place and nothing was overwritten; \
                     check the repository's state on the gateway, do not put the saved copy over \
                     it without checking, then deploy again",
                    escape_control(slug)
                ));
            }
            if missing {
                // 27-54: a `--rollback-run` retry found the save the journal
                // names gone. There is no copy to restore from, so the verdict
                // names none; nothing was written and the journal stays.
                lines.push(format!(
                    "verdict: {}: the saved .git the journal names is gone ({}), so the \
                     repository was not put back and nothing was written to .git; the journal was \
                     kept; restore the repository from its remote with the git module, then clear \
                     the journal as the README's Undoing a run says",
                    escape_control(slug),
                    REASON_GIT_SAVE_MISSING
                ));
            }
            // Any other reason (or none named) keeps the 27-36 verdict, also
            // beside the finding when both kinds are present.
            let repository = repository || !(manifest || changed || missing);
            if repository && git_failed_node_kept_save(result) {
                lines.push(format!(
                    "verdict: {}: the project was deployed, read back equal and recorded; its \
                     git repository was not handed over and nothing was rolled back; restore \
                     the .git by hand from the copy named in the outcome line",
                    escape_control(slug)
                ));
            } else if repository {
                // CodeRabbit #57: no copy was kept (the save itself failed),
                // and the `.git` was never written.
                lines.push(format!(
                    "verdict: {}: the project was deployed, read back equal and recorded; its \
                     git repository was not handed over and nothing was changed in .git (no \
                     copy was taken); resolve the reason named in the outcome line",
                    escape_control(slug)
                ));
            }
        }
        if let Some(slug) = result
            .slug
            .as_ref()
            .filter(|_| !rolled_back && !unsynced && !git_failed)
        {
            lines.push(format!(
                "verdict: {}: the project read back does not equal the artifact; the release record was not written and nothing was restored",
                escape_control(slug)
            ));
            match &result.restore_command {
                Some(command) => {
                    lines.push(format!(
                        "restore (run from the repo root, for gateway {}): {}",
                        escape_control(&result.gateway),
                        escape_control(command)
                    ));
                }
                None => lines.push(
                    "restore: none (the project was created, so no pre-image was saved)"
                        .to_string(),
                ),
            }
        }
    }
    if let Some(reason) = &result.allow_first_change {
        lines.push(format!("first change allowed: {}", escape_control(reason)));
    }
    lines.push(release_drift_line(result));
    if result.allow_downgrade {
        lines.push("downgrade allowed (--allow-downgrade)".to_string());
    }
    lines.push(format!("artifact sha256 {}", result.artifact_sha256));
    lines.push(match &result.live_sha256 {
        Some(live) => format!("live sha256     {live}"),
        None => "live sha256     none (the project is absent from the gateway)".to_string(),
    });
    lines.push(format!(
        "members: {} added, {} changed, {} removed, {} same",
        result.members.added, result.members.changed, result.members.removed, result.members.same
    ));
    for path in result.removed.iter().take(20) {
        lines.push(format!("removed: {}", escape_control(path)));
    }
    if result.removed_count > 20 {
        lines.push(format!(
            "... and {} more removed",
            result.removed_count - 20
        ));
    }
    lines.push(format!(
        "excluded: {} path(s) left out of the artifact",
        result.excluded_count
    ));
    for path in result.excluded.iter().take(20) {
        lines.push(format!("  {}", escape_control(path)));
    }
    if result.excluded_count > 20 {
        lines.push(format!("  ... and {} more", result.excluded_count - 20));
    }
    lines.push(format!(
        "parent: {}",
        result
            .parent
            .as_deref()
            .map_or_else(|| "none".to_string(), escape_control)
    ));
    lines.push(format!(
        "other projects on the gateway: {}",
        result.unmanaged_count
    ));
    // The children of a parent deploy (D-06): a name and a release the
    // gateway and the host reported, so both are escaped.
    if !result.children.is_empty() {
        lines.push("children:".to_string());
        for child in &result.children {
            lines.push(format!(
                "  {}: {} ({})",
                escape_control(&child.name),
                child_status_word(child.status),
                child
                    .release
                    .as_deref()
                    .map_or_else(|| "no record".to_string(), escape_control)
            ));
        }
    }
    lines.extend(git_lines(result));
    lines.extend(owned_tag_lines(result));
    lines.extend(tag_lines(result));
    for warning in &result.warnings {
        lines.push(format!("warning: {}", escape_control(warning)));
    }
    lines
}

/// Ids or paths a git line names before it counts the rest.
const GIT_LINES_SHOWN: usize = 5;

/// `a, b, c (and N more)` over the first [`GIT_LINES_SHOWN`] entries, each
/// escaped; ids shortened when `short`.
fn git_names(list: &[String], count: usize, short: bool) -> String {
    let shown: Vec<String> = list
        .iter()
        .take(GIT_LINES_SHOWN)
        .map(|n| {
            if short {
                short_id(Some(n))
            } else {
                escape_control(n)
            }
        })
        .collect();
    let mut text = shown.join(", ");
    if count > shown.len() {
        text.push_str(&format!(" (and {} more)", count - shown.len()));
    }
    text
}

/// Whether the node the `outcome:` line of a `git_restore_failed` run names
/// (see [`git_restore_failed_line`]) kept a saved copy of its `.git`.
fn git_failed_node_kept_save(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
) -> bool {
    result.git.as_deref().is_some_and(|g| {
        g.nodes
            .iter()
            .find(|n| n.restore.as_ref().is_some_and(|r| r.reason.is_some()))
            .or_else(|| g.nodes.first())
            .is_some_and(|n| n.save.is_some() && n.restore.as_ref().is_some_and(|r| r.save_kept))
    })
}

/// The `outcome:` line of a `git_restore_failed` run (D-09): the deploy is
/// kept; the node whose restore failed, its reason word and its saved copy are
/// named (WR-04). On a pair that is the first node with a reason, not always
/// the master; with none named it falls back to the master.
fn git_restore_failed_line(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
) -> String {
    let node = result.git.as_deref().and_then(|g| {
        g.nodes
            .iter()
            .find(|n| n.restore.as_ref().is_some_and(|r| r.reason.is_some()))
            .or_else(|| g.nodes.first())
    });
    let restore = node.and_then(|n| n.restore.as_ref());
    let reason = restore
        .and_then(|r| r.reason.as_deref())
        .unwrap_or("unknown");
    let name = node.map_or_else(|| "the gateway".to_string(), |n| escape_control(&n.node));
    let copy = match (node.and_then(|n| n.save.as_ref()), restore) {
        (Some(save), Some(restore)) if restore.save_kept => {
            format!("copy at {}", escape_control(&save.path))
        }
        _ => "nothing was changed in .git".to_string(),
    };
    // 27-37: the backup's project.json is the finding, not the repository.
    if reason == REASON_BACKUP_PROJECT_JSON_MISSING {
        return format!(
            "outcome: git_restore_failed (project deployed, project.json not usable on {name}: {}; {})",
            escape_control(reason),
            copy.replacen("copy at", "saved .git copy at", 1)
        );
    }
    format!(
        "outcome: git_restore_failed (project deployed, .git not handed over on {name}: {}; {copy})",
        escape_control(reason)
    )
}

/// Which kinds of failed node a `git_restore_failed` run holds: one with the
/// backup's `project.json` finding (27-37), one whose advance found a file
/// changed under its lock (27-45), one with any other reason, and one whose
/// pending save is gone (27-54).
fn git_failure_kinds(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
) -> (bool, bool, bool, bool) {
    let reasons: Vec<&str> = result.git.as_deref().map_or_else(Vec::new, |g| {
        g.nodes
            .iter()
            .filter_map(|n| n.restore.as_ref().and_then(|r| r.reason.as_deref()))
            .collect()
    });
    (
        reasons.contains(&REASON_BACKUP_PROJECT_JSON_MISSING),
        reasons.iter().any(|r| {
            *r != REASON_BACKUP_PROJECT_JSON_MISSING
                && *r != REASON_GIT_CHANGED
                && *r != REASON_GIT_SAVE_MISSING
        }),
        reasons.contains(&REASON_GIT_CHANGED),
        reasons.contains(&REASON_GIT_SAVE_MISSING),
    )
}

/// The gateway repository's lines (`data.git`, Phase 27): one block per node,
/// then the drift line. Words, branch names, ids, counts and paths only; every
/// name comes from the gateway or the repo, so every name is escaped. Nothing
/// for a project without a `.git`.
fn git_lines(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
) -> Vec<String> {
    let Some(git) = result.git.as_deref() else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for node in &git.nodes {
        let name = escape_control(node.node.trim_start_matches("nodes."));
        let branch = node
            .branch
            .as_deref()
            .map_or_else(|| "no branch".to_string(), escape_control);
        lines.push(format!(
            "git {name}: {} on {branch} at {}",
            node.state,
            short_id(node.head.as_deref())
        ));
        if node.adopted {
            lines.push(format!(
                "  adopted onto {branch} (branch from {})",
                match node.branch_source {
                    Some("git_yaml") => "git.yaml",
                    Some("target") => "target",
                    Some(other) => other,
                    None => "config",
                }
            ));
        }
        let dirty = node.dirty.as_deref().unwrap_or(&[]);
        lines.push(format!(
            "  unpushed {}, not merged {}, dirty {}{}",
            node.unpushed.len(),
            node.not_merged_count,
            node.dirty_count.unwrap_or(0),
            if node.dirty_source == Some("gateway_objects") {
                " (dirty from the gateway's own objects)"
            } else {
                ""
            }
        ));
        if !node.unpushed.is_empty() {
            lines.push(format!(
                "  unpushed: {}",
                git_names(&node.unpushed, node.unpushed.len(), true)
            ));
        }
        if node.not_merged_count > 0 {
            lines.push(format!(
                "  not merged: {}",
                git_names(&node.not_merged, node.not_merged_count, true)
            ));
        }
        if !dirty.is_empty() {
            lines.push(format!(
                "  dirty: {}",
                git_names(dirty, node.dirty_count.unwrap_or(dirty.len()), false)
            ));
        }
        if !node.hazards.is_empty() {
            lines.push(format!(
                "  hazards: {}",
                node.hazards
                    .iter()
                    .map(|h| escape_control(h))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(save) = &node.save {
            // CodeRabbit #61: a missing save (`git_save_missing`) carries the
            // journal's entry, not a copy that exists.
            let missing = node.restore.as_ref().and_then(|r| r.reason.as_deref())
                == Some(REASON_GIT_SAVE_MISSING);
            if missing {
                lines.push(format!(
                    "  saved .git (as the journal names it; it could not be found or read): {}",
                    escape_control(&save.path)
                ));
            } else {
                lines.push(format!(
                    "  saved .git: {} ({} file(s), {} byte(s))",
                    escape_control(&save.path),
                    save.files,
                    save.bytes
                ));
            }
        }
        if let Some(restore) = &node.restore {
            match restore.reason.as_deref() {
                // 27-45: the writes before the changed file are in place.
                Some(reason) if reason == REASON_GIT_CHANGED => lines.push(format!(
                    "  restore: failed ({}); the repository was partly advanced (the writes \
                     before the changed file are in place)",
                    escape_control(reason)
                )),
                // 27-54: the save the journal names is gone; nothing was
                // written, so there is no copy to put back.
                Some(reason) if reason == REASON_GIT_SAVE_MISSING => lines.push(format!(
                    "  restore: failed ({}); the saved .git the journal names is gone, so the \
                     repository was not put back",
                    escape_control(reason)
                )),
                Some(reason) => lines.push(format!(
                    "  restore: failed ({}){}",
                    escape_control(reason),
                    if restore.advanced {
                        "; the repository was advanced"
                    } else {
                        "; the repository was not advanced"
                    }
                )),
                None if restore.restored && !restore.advanced => {
                    lines.push("  restore: restored unchanged (not advanced)".to_string());
                }
                // WR-05: a repository that was left in place and not advanced
                // (K11, a rollback that found it equal) is not "advanced".
                None if !restore.advanced => {
                    lines.push("  restore: .git left in place (not advanced)".to_string());
                }
                None => lines.push(format!(
                    "  restore: {}, advanced to the release{}",
                    if restore.restored {
                        ".git put back"
                    } else {
                        ".git kept in place"
                    },
                    if restore.verified { ", read back" } else { "" }
                )),
            }
            match restore.post_status {
                Some("not_checked") => lines.push("  post status: not checked (D-25)".to_string()),
                Some(word) => lines.push(format!("  post status: {}", escape_control(word))),
                None => {}
            }
            if restore.dropped_count > 0 {
                lines.push(format!(
                    "  dropped by the gateway: {}",
                    restore.dropped_count
                ));
            }
            if node.save.is_some() && restore.reason.as_deref() != Some(REASON_GIT_SAVE_MISSING) {
                lines.push(
                    if restore.save_kept {
                        "  save kept"
                    } else {
                        "  save removed"
                    }
                    .to_string(),
                );
            }
        }
    }
    lines.extend(git_discard_lines(result, git));
    // `--allow-git-sync-hazards` (27-18): the reason is operator text.
    if let Some(reason) = &git.hazards_acknowledged {
        lines.push(format!(
            "git sync hazards acknowledged: {}",
            escape_control(reason)
        ));
    }
    lines.push(if git.expected_drift_complete {
        format!(
            "expected drift: {} (after import)",
            git.expected_drift_count.unwrap_or(0)
        )
    } else {
        "expected drift: unknown until the import".to_string()
    });
    lines
}

/// The `--discard-gateway-changes` lines (27-15, D-05, D-24): `would discard:`
/// in a check and `discarded:` after a run, then the dirty paths. The reason
/// is operator text and the paths and ids come from the gateway, so all of it
/// is escaped. When a node's dirty paths were read from the gateway's own git
/// objects (its HEAD is not on the remote) the count says so.
fn git_discard_lines(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
    git: &ignition_core::actions::deploy_projects::git::GitReport,
) -> Vec<String> {
    let (label, paths, paths_count, commits, evidence, keep_ref) =
        match (&git.discarded, &git.would_discard) {
            (Some(d), _) => (
                "discarded",
                &d.paths,
                d.paths_count,
                &d.commits,
                &d.evidence,
                d.keep_ref.as_deref(),
            ),
            (None, Some(w)) => (
                "would discard",
                &w.paths,
                w.paths_count,
                &w.commits,
                &w.evidence,
                None,
            ),
            (None, None) => return Vec::new(),
        };
    let from_objects = git
        .nodes
        .iter()
        .any(|n| n.dirty_source == Some("gateway_objects"));
    let dirty_part = match (paths_count, from_objects) {
        (0, _) => "no dirty paths".to_string(),
        (n, true) => format!(
            "{n} dirty path(s) (read from the gateway's own git objects; the commit is not on the remote)"
        ),
        (n, false) => format!("{n} dirty path(s)"),
    };
    let commit_part = if commits.is_empty() {
        "no commits".to_string()
    } else {
        format!("commits {}", git_names(commits, commits.len(), true))
    };
    let evidence_path = match &result.run_dir {
        Some(dir) if label == "discarded" => {
            format!("{}/{}", escape_control(dir), escape_control(evidence))
        }
        _ => format!("{} in the run directory", escape_control(evidence)),
    };
    let mut lines = vec![format!(
        "{label}: {dirty_part}; {commit_part}; the live project is kept as {evidence_path}"
    )];
    if !paths.is_empty() {
        lines.push(format!("  dirty: {}", git_names(paths, paths_count, false)));
    }
    match (label, keep_ref) {
        ("discarded", Some(name)) => lines.push(format!(
            "  kept: {} (recover a commit with `git branch <name> <commit>` in the project repository)",
            escape_control(name)
        )),
        ("discarded", None) => lines.push(
            "  kept: no keep-alive ref (no commit was abandoned)".to_string(),
        ),
        _ => lines.push(
            "  kept: abandoned commits under refs/ign-discarded/<run-id>, and the saved repository"
                .to_string(),
        ),
    }
    if let Some(d) = &git.discarded {
        lines.push(format!("  reason: {}", escape_control(&d.reason)));
    }
    lines
}

/// The most tag entries the human form lists before it counts the rest.
const TAG_LINES_SHOWN: usize = 20;

/// The owned tag providers' plan (`data.tags`, Phase 26): one line per
/// provider with its counts, then the first added, changed and live-only
/// paths. Paths and property names only, never a value; every name comes from
/// the repo or the gateway, so every name is escaped. Nothing for a project
/// that owns no provider.
fn owned_tag_lines(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
) -> Vec<String> {
    let Some(tags) = &result.tags else {
        return Vec::new();
    };
    let mut lines = vec![format!(
        "owned tags: {} provider(s), deployed before the project in the same run",
        tags.providers.len()
    )];
    for p in &tags.providers {
        lines.push(format!(
            "  {}: {} added, {} changed, {} same, {} live-only (kept)",
            escape_control(&p.provider),
            p.added,
            p.changed,
            p.same,
            p.drift
        ));
        if p.kept_values + p.removed + p.already_absent + p.non_canonical > 0 {
            lines.push(format!(
                "  {}: {} kept value(s), {} removed, {} already absent, {} non-canonical file finding(s)",
                escape_control(&p.provider),
                p.kept_values,
                p.removed,
                p.already_absent,
                p.non_canonical
            ));
        }
        if p.first_change {
            lines.push(format!(
                "  {}: first deploy of the provider by this tool, changes need --allow-first-change",
                escape_control(&p.provider)
            ));
        }
    }
    let more = |lines: &mut Vec<String>, shown: usize, count: usize, what: &str| {
        if count > shown {
            lines.push(format!("  ... and {} more {what}", count - shown));
        }
    };
    for path in tags.added.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!("  add {}", escape_control(path)));
    }
    more(
        &mut lines,
        tags.added.len().min(TAG_LINES_SHOWN),
        tags.added_count,
        "added",
    );
    for change in tags.changed.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!(
            "  changed {} ({}{})",
            escape_control(&change.path),
            change
                .properties
                .iter()
                .map(|p| escape_control(p))
                .collect::<Vec<_>>()
                .join(", "),
            if change.restart_likely {
                "; restart likely"
            } else {
                ""
            }
        ));
    }
    more(
        &mut lines,
        tags.changed.len().min(TAG_LINES_SHOWN),
        tags.changed_count,
        "changed",
    );
    for path in tags.drift.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!("  live-only {}", escape_control(path)));
    }
    more(
        &mut lines,
        tags.drift.len().min(TAG_LINES_SHOWN),
        tags.drift_count,
        "live-only",
    );
    for path in tags.removed.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!(
            "  removed {} (deleted only with --allow-destructive)",
            escape_control(path)
        ));
    }
    more(
        &mut lines,
        tags.removed.len().min(TAG_LINES_SHOWN),
        tags.removed_count,
        "removed",
    );
    for path in tags.kept_values.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!("  kept value {}", escape_control(path)));
    }
    more(
        &mut lines,
        tags.kept_values.len().min(TAG_LINES_SHOWN),
        tags.kept_values_count,
        "kept value(s)",
    );
    for finding in tags.non_canonical.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!(
            "  non-canonical {} ({})",
            escape_control(&finding.file),
            finding.reason
        ));
    }
    more(
        &mut lines,
        tags.non_canonical.len().min(TAG_LINES_SHOWN),
        tags.non_canonical_count,
        "non-canonical",
    );
    for path in tags.carried.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!(
            "  carried {} (Overwrite with its live value)",
            escape_control(path)
        ));
    }
    more(
        &mut lines,
        tags.carried.len().min(TAG_LINES_SHOWN),
        tags.carried_count,
        "carried",
    );
    // 26-20: what the run deleted through the tag-delete route.
    for path in tags.deleted.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!("  deleted {}", escape_control(path)));
    }
    more(
        &mut lines,
        tags.deleted.len().min(TAG_LINES_SHOWN),
        tags.deleted_count,
        "deleted",
    );
    if tags.deleted_count > 0 {
        lines.push(format!(
            "  deleted: {} tag path(s) through the tag-delete route",
            tags.deleted_count
        ));
    }
    if let Some(verify) = &tags.verify {
        lines.push(format!(
            "  verify: {} after {} read(s) in {:.1} s{}",
            if verify.equal { "equal" } else { "NOT EQUAL" },
            verify.reads,
            verify.elapsed_s,
            if verify.settled { "" } else { " (unsettled)" }
        ));
    }
    if let Some(route) = &tags.delete_route {
        lines.push(delete_route_line(route));
    }
    // Phase 26 hardening: the shape-changed nodes a prune batch sent its
    // node without first, and created nodes a rollback would leave behind.
    if tags.pruned_count > 0 {
        lines.push(format!(
            "  {} shape-changed node(s) removed before their node's full body",
            tags.pruned_count
        ));
        for path in tags.pruned.iter().take(TAG_LINES_SHOWN) {
            lines.push(format!("  pruned {}", escape_control(path)));
        }
        more(
            &mut lines,
            tags.pruned.len().min(TAG_LINES_SHOWN),
            tags.pruned_count,
            "pruned",
        );
    }
    if tags.undo_manual_count > 0 {
        lines.push(format!(
            "  {} created node(s) the automatic rollback cannot remove (needs \
             --allow-manual-undo; delete them by hand if the run rolls back)",
            tags.undo_manual_count
        ));
        for path in tags.undo_manual.iter().take(TAG_LINES_SHOWN) {
            lines.push(format!("  manual undo {}", escape_control(path)));
        }
        more(
            &mut lines,
            tags.undo_manual.len().min(TAG_LINES_SHOWN),
            tags.undo_manual_count,
            "manual undo",
        );
    }
    if let Some(rollback) = &tags.rollback {
        lines.extend(rollback_lines(rollback, result.check));
    }
    // 26-13: the backup of a pair, compared as configuration only.
    if let Some(backup) = &tags.backup {
        lines.push(format!(
            "  backup: {} after {} s{}{}",
            match backup.reason {
                None => "converged".to_string(),
                Some(reason) => format!("NOT converged ({})", reason.as_str()),
            },
            backup.elapsed_s,
            if backup.resync_sent {
                ", one resync sent to the master"
            } else {
                ""
            },
            if backup.differing.is_empty() {
                String::new()
            } else {
                format!(
                    "; differs: {}",
                    backup
                        .differing
                        .iter()
                        .map(|p| escape_control(p))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        ));
    }
    for warning in &tags.warnings {
        lines.push(format!("  warning: {}", escape_control(warning)));
    }
    lines.push(format!("tags sha256     {}", tags.tags_sha256));
    lines.push(format!("live tags sha256 {}", tags.live_sha256));
    lines.push(format!("tags plan_sha256 {}", tags.plan_sha256));
    lines
}

/// `data.tags.delete_route` in one human line (26-19): whether a rollback
/// can remove the tags a run creates. Names, a version and a slug only.
fn delete_route_line(route: &ignition_core::deploy::tag_plan::TagDeleteRouteReport) -> String {
    let names = |items: &[String]| {
        items
            .iter()
            .map(|item| escape_control(item))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !route.configured {
        return if route.missing.is_empty() {
            "  tag-delete route: not configured".to_string()
        } else {
            format!(
                "  tag-delete route: not configured (missing: {})",
                names(&route.missing)
            )
        };
    }
    if !route.ready {
        return format!(
            "  tag-delete route: NOT ready ({}); a rollback cannot remove created tags",
            escape_control(route.problem.as_deref().unwrap_or("no handshake"))
        );
    }
    format!(
        "  tag-delete route: ready (route version {}){}",
        escape_control(route.route_version.as_deref().unwrap_or("unknown")),
        if route.providers_not_allowed.is_empty() {
            String::new()
        } else {
            format!(
                "; it does not allow {}",
                names(&route.providers_not_allowed)
            )
        }
    )
}

/// `data.tags.rollback` in the human form (26-11): the cause, what was put
/// back and the rollback verify. Paths, provider names and counts only. In
/// a `--check --rollback-run` (26-12) it is what the undo would put back,
/// and the nodes it could not remove.
fn rollback_lines(
    rollback: &ignition_core::deploy::tag_plan::TagRollback,
    check: bool,
) -> Vec<String> {
    let mut lines = vec![format!(
        "  rollback ({}): {}",
        escape_control(&rollback.cause),
        escape_control(&rollback.detail)
    )];
    let restored = if check { "would restore" } else { "restored" };
    let carried: std::collections::BTreeSet<&String> = rollback.carried.iter().collect();
    for path in rollback.reimported.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!(
            "  {restored} {}{}",
            escape_control(path),
            if carried.contains(path) {
                " (Overwrite with its live value)"
            } else {
                ""
            }
        ));
    }
    let shown = rollback.reimported.len().min(TAG_LINES_SHOWN);
    if rollback.reimported_count > shown {
        lines.push(format!(
            "  ... and {} more {restored}",
            rollback.reimported_count - shown
        ));
    }
    let prune = if check { "would prune" } else { "pruned" };
    for path in rollback.pruned.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!(
            "  {prune} {} (shape changed by the run; removed before its node's full pre-image)",
            escape_control(path)
        ));
    }
    let shown = rollback.pruned.len().min(TAG_LINES_SHOWN);
    if rollback.pruned_count > shown {
        lines.push(format!(
            "  ... and {} more {prune}",
            rollback.pruned_count - shown
        ));
    }
    let removed = if check { "would remove" } else { "removed" };
    for path in rollback.deleted.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!(
            "  {removed} {} (created by the run, through the tag-delete route)",
            escape_control(path)
        ));
    }
    let shown = rollback.deleted.len().min(TAG_LINES_SHOWN);
    if rollback.deleted_count > shown {
        lines.push(format!(
            "  ... and {} more {removed}",
            rollback.deleted_count - shown
        ));
    }
    for path in rollback.undeletable.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!(
            "  cannot remove {} (created by the run; the tag-delete route cannot remove it)",
            escape_control(path)
        ));
    }
    if rollback.groups_restored {
        lines.push("  tag groups put back from the run's snapshot".to_string());
    }
    for provider in &rollback.provider_restored {
        lines.push(format!(
            "  provider {}: settings put back",
            escape_control(provider)
        ));
    }
    for provider in &rollback.provider_deleted {
        lines.push(format!(
            "  provider {}: deleted (the run created it)",
            escape_control(provider)
        ));
    }
    if rollback.project_reimported {
        lines.push("  project imported again from its pre-image".to_string());
    }
    if let Some(verify) = &rollback.verify {
        lines.push(format!(
            "  rollback verify: {} after {} read(s) in {:.1} s{}",
            if verify.equal { "equal" } else { "NOT EQUAL" },
            verify.reads,
            verify.elapsed_s,
            if verify.settled { "" } else { " (unsettled)" }
        ));
    }
    lines
}

/// The `tags:` block of the human form: what the project uses that the target
/// lacks, a provider the target does not have, a read that failed, and always
/// the limits of the check. A failed read is said as NOT CHECKED and never as
/// "no missing tag paths". Every value comes from a repo or a gateway, so
/// every value is escaped.
fn tag_lines(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
) -> Vec<String> {
    let mut lines = Vec::new();
    let unavailable = result
        .missing_tags_unavailable
        .as_deref()
        .unwrap_or_default();
    for entry in unavailable {
        lines.push(format!(
            "tags: NOT CHECKED ({}): {}",
            entry
                .provider
                .as_deref()
                .map_or_else(|| "every provider".to_string(), escape_control),
            escape_control(&entry.reason)
        ));
    }
    let missing = result.missing_tags_count.unwrap_or(0);
    if missing > 0 {
        lines.push(format!(
            "tags: {missing} tag path(s) the project uses are not on gateway {}",
            escape_control(&result.gateway)
        ));
        for tag in result.missing_tags.iter().flatten().take(TAG_LINES_SHOWN) {
            lines.push(format!(
                "  {}  used in {}",
                escape_control(&tag.path),
                tag.files
                    .iter()
                    .map(|file| escape_control(file))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if missing > TAG_LINES_SHOWN {
            lines.push(format!("  ... and {} more", missing - TAG_LINES_SHOWN));
        }
    }
    let unknown = result.missing_tags_unknown_providers_count.unwrap_or(0);
    if unknown > 0 {
        lines.push(format!(
            "tags: {unknown} provider(s) the project references are not on gateway {}",
            escape_control(&result.gateway)
        ));
        for entry in result
            .missing_tags_unknown_providers
            .iter()
            .flatten()
            .take(TAG_LINES_SHOWN)
        {
            lines.push(format!(
                "  {}: {} path(s), used in {}",
                escape_control(&entry.provider),
                entry.path_count,
                entry
                    .files
                    .iter()
                    .map(|file| escape_control(file))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if unknown > TAG_LINES_SHOWN {
            lines.push(format!("  ... and {} more", unknown - TAG_LINES_SHOWN));
        }
    }
    if unavailable.is_empty() && missing == 0 && unknown == 0 {
        lines.push("tags: no missing tag paths found".to_string());
    }
    lines.push(format!(
        "tags: {}",
        ignition_core::deploy::project_tags::MISSING_TAGS_LIMIT
    ));
    lines
}

/// The word a child's status is printed as; a mismatch stands out.
fn child_status_word(status: ignition_core::actions::deploy_projects::ChildStatus) -> &'static str {
    use ignition_core::actions::deploy_projects::ChildStatus;
    match status {
        ChildStatus::Ok => "ok",
        ChildStatus::Mismatch => "MISMATCH",
        ChildStatus::Unverified => "unverified",
    }
}

/// `ign deploy projects --check` human form: the project, the release and the
/// one last deployed, the action, both hashes, the member counts, the removed paths (at most 20), the count of
/// paths left out of the artifact with the first 20, and the count of other
/// projects. Names, hashes and counts only; no member bytes.
fn render_deploy_projects_human(
    result: &ignition_core::actions::deploy_projects::DeployProjectsResult,
) {
    for line in deploy_projects_human_lines(result) {
        println!("{line}");
    }
}

fn render_deploy_rehearsal_human(
    result: &ignition_core::actions::deploy_projects::DeployRehearsalResult,
) {
    for line in deploy_rehearsal_human_lines(result) {
        println!("{line}");
    }
}

/// `ign deploy projects --rehearse` human form: the verdict, the id and the
/// record, the seed, the forward and rollback verifies with their first
/// mismatches and prunes, the cleanup, then the warnings. Paths, names,
/// hashes and counts only.
fn deploy_rehearsal_human_lines(
    result: &ignition_core::actions::deploy_projects::DeployRehearsalResult,
) -> Vec<String> {
    let r = &result.rehearsal;
    let mut lines = vec![
        format!(
            "rehearsal of {} {} (env {}) on {} (env {}): {}{}",
            escape_control(&result.project),
            escape_control(&result.release),
            escape_control(&result.env),
            escape_control(&r.gateway),
            escape_control(&r.env),
            r.verdict,
            r.failed_at
                .as_deref()
                .map(|at| format!(" at {at}"))
                .unwrap_or_default()
        ),
        format!("rehearsal id {}", r.id),
        format!("record {}", escape_control(&r.record)),
        format!("run directory {}", escape_control(&r.run_dir)),
    ];
    for provider in &r.seed.providers {
        lines.push(format!(
            "  seed [{}] {} node(s), settings {}{}",
            escape_control(&provider.provider),
            provider.nodes,
            provider.settings,
            provider
                .reason
                .as_deref()
                .map(|why| format!(" ({})", escape_control(why)))
                .unwrap_or_default()
        ));
    }
    if r.seed.groups != "none" {
        lines.push(format!("  seed tag groups: {}", r.seed.groups));
    }
    for mismatch in r.seed.mismatches.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!("  seed differs {}", escape_control(mismatch)));
    }
    let verify_line =
        |what: &str, verify: Option<&ignition_core::deploy::tag_plan::TagVerify>| match verify {
            Some(v) => format!(
                "  {what} verify: {} after {} read(s), {} mismatch(es)",
                if v.equal { "equal" } else { "differs" },
                v.reads,
                v.mismatches_count
            ),
            None => format!("  {what} verify: not reached"),
        };
    lines.push(verify_line("forward", r.forward.verify.as_ref()));
    if let Some(v) = &r.forward.verify {
        for m in v.mismatches.iter().take(TAG_LINES_SHOWN) {
            lines.push(format!("  forward differs {}", escape_control(m)));
        }
    }
    if let Some(detail) = &r.forward.detail {
        lines.push(format!("  forward stopped: {}", escape_control(detail)));
    }
    for path in r.forward.pruned.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!("  forward pruned {}", escape_control(path)));
    }
    lines.push(if r.rollback.green {
        verify_line("rollback", r.rollback.verify.as_ref())
    } else {
        "  rollback: red".to_string()
    });
    if let Some(detail) = &r.rollback.detail {
        lines.push(format!("  rollback left: {}", escape_control(detail)));
    }
    for path in r.rollback.pruned.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!("  rollback pruned {}", escape_control(path)));
    }
    for path in r.rollback.undo_manual.iter().take(TAG_LINES_SHOWN) {
        lines.push(format!(
            "  rollback left (manual undo) {}",
            escape_control(path)
        ));
    }
    for provider in &r.cleanup {
        lines.push(format!(
            "  cleanup re-seeded [{}]",
            escape_control(provider)
        ));
    }
    lines.push(format!("tags_sha256 {}", r.tags_sha256));
    lines.push(format!("live_tags_sha256 {}", r.live_tags_sha256));
    lines.push(format!("ign version {}", escape_control(&r.ign_version)));
    for warning in &result.warnings {
        lines.push(format!("warning: {}", escape_control(warning)));
    }
    lines
}

/// `ign deploy apply` human form: the outcome line, the run, the counts, the
/// backup, the restart-pending lines, then the warnings. Counts, ids, paths and
/// codes only; no file bytes. Progress lines went to stderr while the run
/// went (`ign deploy apply:` prefix); warnings repeat on stderr.
fn render_deploy_apply_human(result: &ignition_core::actions::deploy_apply::DeployApplyResult) {
    use ignition_core::deploy::apply::OutcomeKind;
    println!(
        "apply {} ({}, mode {}) via {}: {}",
        result.gateway,
        result.env,
        result.mode,
        result.transport,
        result.outcome.as_str()
    );
    match (&result.run_id, &result.run_dir) {
        (Some(id), Some(dir)) => {
            println!("run {id}");
            println!("run directory {dir}");
        }
        _ => println!("run none (nothing to apply)"),
    }
    println!(
        "{} written, {} deleted",
        result.written.len(),
        result.deleted.len()
    );
    if result.outcome == OutcomeKind::RolledBack {
        let cause = result.cause.map_or("unknown", |c| c.as_str());
        println!("rolled back: {cause}");
        println!("the pre-apply snapshot was restored; the gateway runs what it ran before");
    }
    if result.outcome != OutcomeKind::Noop {
        match (&result.gwbk, result.skip_gwbk) {
            (Some(name), _) => println!("backup {name}"),
            (None, true) => println!("backup skipped (--skip-gwbk)"),
            (None, false) => println!("backup none taken"),
        }
        for entry in &result.restart_pending_new {
            println!("restart pending (new): {entry}");
        }
        for entry in &result.restart_pending {
            if !result.restart_pending_new.contains(entry) {
                println!("restart pending: {entry}");
            }
        }
    }
    if let Some(backup) = result.backup.as_deref() {
        render_backup_report_human(backup);
    }
    println!("plan_sha256 {}", result.plan_sha256);
    eprint_excluded_tag_providers(&result.excluded_tag_providers);
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
}

/// The backup block of `ign deploy apply` and `ign deploy verify --node`
/// (24-08, 24-09, D-04, D-09): the verdict, the seconds waited, the resync if
/// one was sent, then one line per check. The reason is one of four fixed
/// words; the check lines carry ids, statuses and the checks' own value-free
/// details.
fn render_backup_report_human(backup: &ignition_core::deploy::pair::BackupReport) {
    match (backup.converged, backup.reason) {
        (true, _) => println!("backup: converged"),
        (false, Some(reason)) => println!("backup: NOT converged ({})", reason.as_str()),
        (false, None) => println!("backup: NOT converged"),
    }
    // `deploy verify` never waits: a zero budget has no wait to report.
    if backup.budget_s > 0 {
        println!(
            "backup waited {} s of {} s",
            backup.waited_s, backup.budget_s
        );
        match &backup.resync {
            Some(resync) => match &resync.code {
                Some(code) => println!("backup resync sent: failed ({code})"),
                None => println!("backup resync sent: ok={}", resync.ok),
            },
            None => println!("backup resync not sent"),
        }
    }
    for check in &backup.checks {
        println!(
            "  {}: {} {}",
            backup_check_word(check.id),
            check.status.word(),
            check.detail
        );
        for finding in &check.findings {
            println!(
                "    {} {} {}{}",
                finding.code,
                finding.subject,
                finding.detail,
                warn_suffix(finding)
            );
        }
    }
}

/// ` (warn)` after a finding that does not count against its check (quick
/// 261031-bbs, P9); empty for every other finding, so their lines are as
/// before.
fn warn_suffix(finding: &ignition_core::deploy::verify::Finding) -> &'static str {
    if finding.status == Some(ignition_core::deploy::verify::CheckStatus::Warn) {
        " (warn)"
    } else {
        ""
    }
}

/// The word a backup check id serializes as.
fn backup_check_word(id: ignition_core::deploy::pair::BackupCheckId) -> &'static str {
    use ignition_core::deploy::pair::BackupCheckId;
    match id {
        BackupCheckId::Redundancy => "redundancy",
        BackupCheckId::Mode => "mode",
        BackupCheckId::ReadBack => "read_back",
        BackupCheckId::Files => "files",
    }
}

/// `ign deploy rollback` human form: the outcome line, the run being rolled
/// back, this rollback's own run, the counts, any live change that was
/// overwritten, the restart-pending lines, then the warnings. Counts, ids,
/// paths and codes only. Progress lines went to stderr while the run went
/// (`ign deploy rollback:` prefix); warnings repeat on stderr.
fn render_deploy_rollback_human(
    result: &ignition_core::actions::deploy_apply::DeployRollbackResult,
) {
    println!(
        "rollback {} ({}, mode {}): {}",
        result.gateway,
        result.env,
        result.mode,
        result.outcome.as_str()
    );
    use ignition_core::deploy::apply::RollbackKind;
    match result.outcome {
        RollbackKind::Restored => println!("rolled back run {}", result.target_run_id),
        RollbackKind::Cleared => println!(
            "cleared interrupted run {}: it had changed nothing, so nothing was restored",
            result.target_run_id
        ),
    }
    println!("run {}", result.run_id);
    println!("run directory {}", result.run_dir);
    println!(
        "{} restored, {} deleted",
        result.restored.len(),
        result.deleted.len()
    );
    if !result.discarded_live_changes.is_empty() {
        println!(
            "discarded {} live change(s) made after the run:",
            result.discarded_live_changes.len()
        );
        for path in &result.discarded_live_changes {
            println!("  {path}");
        }
    }
    for entry in &result.restart_pending_new {
        println!("restart pending (new): {entry}");
    }
    for entry in &result.restart_pending {
        if !result.restart_pending_new.contains(entry) {
            println!("restart pending: {entry}");
        }
    }
    // 26-13 (F1): the backup after the restore, as an apply reports it.
    if let Some(backup) = &result.backup {
        render_backup_report_human(backup);
    }
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
}

/// The progress prefix of `ign deploy apply` (stderr, human mode only).
pub(crate) const APPLY_PROGRESS_PREFIX: &str = "ign deploy apply:";

/// The progress prefix of `ign deploy rollback` (stderr, human mode only).
pub(crate) const ROLLBACK_PROGRESS_PREFIX: &str = "ign deploy rollback:";

/// The progress prefix of `ign deploy projects` (stderr, human mode only).
pub(crate) const PROJECTS_PROGRESS_PREFIX: &str = "ign deploy projects:";

/// Prints one stderr progress line per step of a project deploy, prefixed
/// with [`PROJECTS_PROGRESS_PREFIX`]. Stdout stays the envelope or the human
/// result. The events carry ids, counts, flags and codes only, so no project
/// file content, secret or hash reaches the line, and every id still goes
/// through [`escape_control`].
pub(crate) struct StderrProjectsObserver;

impl ignition_core::actions::deploy_projects::ProjectsObserver for StderrProjectsObserver {
    fn event(&self, e: &ignition_core::actions::deploy_projects::ProjectsEvent) {
        eprintln!("{PROJECTS_PROGRESS_PREFIX} {}", describe_projects_event(e));
    }
}

/// The progress line of one project-deploy event (without the prefix).
pub(crate) fn describe_projects_event(
    e: &ignition_core::actions::deploy_projects::ProjectsEvent,
) -> String {
    use ignition_core::actions::deploy_projects::ProjectsEvent;
    use ignition_core::deploy::projects::ProjectAction;
    match e {
        ProjectsEvent::DesignersPoll { open } => {
            format!("waiting for Designer sessions to close: {open} open")
        }
        ProjectsEvent::DesignersProceed { sessions } => format!(
            "proceeding over {} open Designer session(s) (--designers proceed)",
            sessions.len()
        ),
        ProjectsEvent::DesignersSkipped => {
            "Designer check skipped (the project itself is not changed)".to_string()
        }
        ProjectsEvent::RunStarted { run_id, action } => format!(
            "run {} started: {}",
            escape_control(run_id),
            match action {
                ProjectAction::Create => "create",
                ProjectAction::Skip => "skip",
                ProjectAction::Import => "import",
                ProjectAction::Record => "record the release only",
            }
        ),
        ProjectsEvent::PreImageExported { bytes } => {
            format!("pre-image saved to the run directory ({bytes} bytes)")
        }
        ProjectsEvent::TagsPreImageExported { provider, bytes } => format!(
            "tag pre-image of provider {} saved to the run directory ({bytes} bytes)",
            escape_control(provider)
        ),
        ProjectsEvent::TagImportSent {
            provider,
            path,
            policy,
            nodes,
            carry,
            pruned,
        } => format!(
            "tag import sent: {nodes} node(s) into provider {} below {} ({policy}{}{})",
            escape_control(provider),
            if path.is_empty() {
                "the provider root".to_string()
            } else {
                escape_control(path)
            },
            if *carry { ", live values carried" } else { "" },
            if pruned.is_empty() {
                String::new()
            } else {
                format!(
                    ", without {} shape-changed node(s) before the full body",
                    pruned.len()
                )
            }
        ),
        ProjectsEvent::TagValuesCarried {
            provider,
            path,
            nodes,
        } => format!(
            "provider {} read again: the live values of {nodes} node(s) below {} are carried into the next import",
            escape_control(provider),
            if path.is_empty() {
                "the provider root".to_string()
            } else {
                escape_control(path)
            }
        ),
        ProjectsEvent::TagGroupsWritten {
            providers,
            written,
            deleted,
        } => format!(
            "tag groups of {} committed, scanned and read back ({written} file(s) written, {deleted} deleted)",
            providers
                .iter()
                .map(|p| escape_control(p))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ProjectsEvent::TagProviderSettingsApplied { provider, action } => format!(
            "tag provider {} settings applied ({action}) and read back equal to the repo",
            escape_control(provider)
        ),
        ProjectsEvent::TagImportAnswered { provider, clean } => format!(
            "tag import into provider {} answered{}",
            escape_control(provider),
            if *clean { "" } else { " with failures" }
        ),
        ProjectsEvent::TagsVerified { provider, equal } => {
            if *equal {
                format!(
                    "tag verify green: provider {} holds the tags as the repo does",
                    escape_control(provider)
                )
            } else {
                format!(
                    "tag verify NOT green: provider {} does not hold the tags as the repo does",
                    escape_control(provider)
                )
            }
        }
        ProjectsEvent::ImportSent { overwrite } => {
            if *overwrite {
                "import sent (the live project is replaced)".to_string()
            } else {
                "import sent (the project is created)".to_string()
            }
        }
        ProjectsEvent::ImportAnswered => "import answered".to_string(),
        ProjectsEvent::Verified { equal } => {
            if *equal {
                "verify green: the project equals the artifact".to_string()
            } else {
                "verify NOT green: the project does not equal the artifact".to_string()
            }
        }
        ProjectsEvent::RecordWritten => "release record written".to_string(),
        ProjectsEvent::RecordFailed { code } => {
            format!("release record not written ({})", escape_control(code))
        }
        ProjectsEvent::TagRecordWritten { provider } => format!(
            "tag record of provider {} written",
            escape_control(provider)
        ),
        ProjectsEvent::TagRecordFailed { provider, code } => format!(
            "tag record of provider {} not written ({})",
            escape_control(provider),
            escape_control(code)
        ),
        ProjectsEvent::ChildrenSettling { children } => format!(
            "checking {} child project(s) against their last releases (waiting for their exports to settle)",
            children.len()
        ),
        ProjectsEvent::ChildChecked { name, status } => format!(
            "child {}: {}",
            escape_control(name),
            child_status_word(*status)
        ),
        ProjectsEvent::RollbackStarted { cause } => format!(
            "rollback started ({}): putting back what the run wrote",
            cause.as_str()
        ),
        ProjectsEvent::ProjectRestored { equal } => {
            if *equal {
                "project imported again from its pre-image and read back equal".to_string()
            } else {
                "project imported again from its pre-image, NOT equal when read back".to_string()
            }
        }
        ProjectsEvent::TagGroupsRestored { providers } => format!(
            "tag groups of {} put back from the run's snapshot",
            providers
                .iter()
                .map(|p| escape_control(p))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ProjectsEvent::TagProviderRestored { provider, action } => {
            if *action == "delete" {
                format!(
                    "tag provider {} deleted (the run created it)",
                    escape_control(provider)
                )
            } else {
                format!(
                    "tag provider {} settings put back from the pre-image",
                    escape_control(provider)
                )
            }
        }
        ProjectsEvent::RollbackVerified { equal } => {
            if *equal {
                "rollback verify green: the owned providers equal their pre-images".to_string()
            } else {
                "rollback verify NOT green: the owned providers differ from their pre-images"
                    .to_string()
            }
        }
        ProjectsEvent::TagDeleteSent {
            provider,
            paths,
            rollback,
        } => format!(
            "tag delete sent to the tag-delete route: provider {}, {} path(s){}",
            escape_control(provider),
            paths.len(),
            if *rollback {
                " the run created (rollback)"
            } else {
                ""
            }
        ),
        ProjectsEvent::TagDeleteAnswered {
            provider,
            clean,
            deleted,
        } => format!(
            "tag delete in provider {} answered: {deleted} removed{}",
            escape_control(provider),
            if *clean { "" } else { ", NOT clean" }
        ),
        ProjectsEvent::HostPreImageWritten { files } => {
            format!("pre-image kept on the gateway host ({files} file(s))")
        }
        ProjectsEvent::JournalWritten { state } => format!("host journal written: {state}"),
        ProjectsEvent::JournalCleared => "host journal cleared".to_string(),
        ProjectsEvent::BackupWaitStarted { budget_s } => {
            format!("waiting up to {budget_s} s for the backup node to hold the owned tags")
        }
        ProjectsEvent::BackupResync { ok, code } => match code {
            Some(code) => {
                format!("backup not converged: sent one resync to the master (failed: {code})")
            }
            None => format!("backup not converged: sent one resync to the master (ok={ok})"),
        },
        ProjectsEvent::BackupVerdict { converged, reason } => match reason {
            Some(reason) => format!("backup node does not hold the owned tags ({reason})"),
            None => format!("backup node holds the owned tags: converged={converged}"),
        },
        ProjectsEvent::GitStateRead {
            node,
            state,
            branch,
            head,
            ..
        } => format!(
            "git {}: {state} on {} at {}",
            escape_control(node.trim_start_matches("nodes.")),
            escape_control(branch.as_deref().unwrap_or("no branch")),
            short_id(head.as_deref())
        ),
        ProjectsEvent::GitSaved {
            node, files, bytes, ..
        } => format!(
            "git {}: .git saved ({files} file(s), {bytes} byte(s))",
            escape_control(node.trim_start_matches("nodes."))
        ),
        ProjectsEvent::GitDiscarded {
            node,
            evidence,
            commits,
            paths,
        } => format!(
            "git {}: discarding {paths} live path(s) and {commits} commit(s); the evidence is \
             at {}",
            escape_control(node.trim_start_matches("nodes.")),
            escape_control(evidence)
        ),
        ProjectsEvent::GitRestored { node } => format!(
            "git {}: .git put back from the save",
            escape_control(node.trim_start_matches("nodes."))
        ),
        ProjectsEvent::GitAdvanced {
            node,
            release_commit,
            ..
        } => format!(
            "git {}: repository advanced to {}",
            escape_control(node.trim_start_matches("nodes.")),
            short_id(Some(release_commit))
        ),
        ProjectsEvent::GitSaveRemoved { node, .. } => format!(
            "git {}: save removed",
            escape_control(node.trim_start_matches("nodes."))
        ),
        ProjectsEvent::GitRestoreFailed { node, reason, path } => format!(
            "git {}: .git not handed over ({}){}",
            escape_control(node.trim_start_matches("nodes.")),
            escape_control(reason),
            match path {
                Some(path) => format!("; the saved copy is at {}", escape_control(path)),
                None => String::new(),
            }
        ),
        ProjectsEvent::Finished { outcome } => format!("finished: {}", outcome.as_str()),
    }
}

/// The first 12 characters of a commit id, escaped; `none` for a missing one.
fn short_id(id: Option<&str>) -> String {
    match id {
        Some(id) => escape_control(&id.chars().take(12).collect::<String>()),
        None => "none".to_string(),
    }
}

/// Prints one stderr progress line per engine step, prefixed with the verb
/// that is running ([`APPLY_PROGRESS_PREFIX`] or [`ROLLBACK_PROGRESS_PREFIX`]).
/// Stdout stays the envelope (T-23-56). The
/// engine reports no event before the sftp upload of a large tree, which is
/// silent for up to about 9 minutes at 1,520 files (23-10), so the observer
/// remembers the file count of `run_started` and announces the staging at
/// the step that always precedes it (`gwbk_downloaded` or `gwbk_skipped`).
/// Only ids, counts, codes and paths are printed (the events carry nothing
/// else).
pub(crate) struct StderrApplyObserver {
    prefix: &'static str,
    files: std::sync::atomic::AtomicUsize,
}

impl Default for StderrApplyObserver {
    fn default() -> Self {
        Self::with_prefix(APPLY_PROGRESS_PREFIX)
    }
}

impl StderrApplyObserver {
    /// An observer that prints `prefix` before each line.
    pub(crate) fn with_prefix(prefix: &'static str) -> Self {
        Self {
            prefix,
            files: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl ignition_core::deploy::apply::ApplyObserver for StderrApplyObserver {
    fn event(&self, e: &ignition_core::deploy::apply::ApplyEvent) {
        use ignition_core::deploy::apply::ApplyEvent;
        use std::sync::atomic::Ordering;
        if let ApplyEvent::RunStarted {
            writes, deletes, ..
        } = e
        {
            self.files.store(writes + deletes, Ordering::Relaxed);
        }
        for line in describe_apply_event(e, self.files.load(Ordering::Relaxed)) {
            eprintln!("{} {line}", self.prefix);
        }
    }
}

/// The progress lines of one engine event (without the prefix). `files` is
/// the run's write plus delete count from `run_started`.
pub(crate) fn describe_apply_event(
    e: &ignition_core::deploy::apply::ApplyEvent,
    files: usize,
) -> Vec<String> {
    use ignition_core::deploy::apply::ApplyEvent;
    let staging = || {
        format!(
            "staging {files} file(s) on the host before the lock is taken: this step prints \
             nothing until it ends and can take several minutes for a large tree"
        )
    };
    match e {
        ApplyEvent::RunStarted {
            run_id,
            writes,
            deletes,
        } => vec![format!(
            "run {run_id} started: {writes} write(s), {deletes} delete(s)"
        )],
        ApplyEvent::PreflightChecks { checks } => vec![format!(
            "preflight checks: {}",
            checks
                .iter()
                .map(|(id, status)| format!("{id}={status}"))
                .collect::<Vec<_>>()
                .join(" ")
        )],
        ApplyEvent::DesignersPoll { open } => {
            vec![format!(
                "waiting for Designer sessions to close: {open} open"
            )]
        }
        ApplyEvent::DesignersProceed { sessions } => vec![format!(
            "proceeding over {} open Designer session(s) (--designers proceed)",
            sessions.len()
        )],
        ApplyEvent::GwbkDownloaded { bytes } => {
            vec![format!("backup taken ({bytes} bytes)"), staging()]
        }
        ApplyEvent::GwbkSkipped => vec!["backup skipped (--skip-gwbk)".to_string(), staging()],
        ApplyEvent::Staged { files } => vec![format!("staged {files} file(s)")],
        ApplyEvent::LockAcquired { hold_s } => {
            vec![format!("scan-lock taken for {hold_s} s")]
        }
        ApplyEvent::Committed { moved, deleted } => {
            vec![format!("committed: {moved} moved, {deleted} deleted")]
        }
        ApplyEvent::LockVerdict { held } => vec![if *held {
            "scan-lock still held".to_string()
        } else {
            "scan-lock lapsed before the scan".to_string()
        }],
        ApplyEvent::ScanDone => vec!["config scan complete".to_string()],
        ApplyEvent::VerifyDone { ok } => {
            vec![format!("verify {}", if *ok { "green" } else { "red" })]
        }
        ApplyEvent::VerifyChecks { checks } => vec![format!(
            "verify checks: {}",
            checks
                .iter()
                .map(|(id, status, _)| format!("{id}={status}"))
                .collect::<Vec<_>>()
                .join(" ")
        )],
        ApplyEvent::Finalized => vec!["run recorded".to_string()],
        ApplyEvent::CommitInterrupted { code } => vec![format!(
            "the commit failed ({code}) and left this run's journal on the host: recover it \
             with `ign deploy rollback --run <run id>`"
        )],
        ApplyEvent::RestoreStarted { cause } => vec![match cause {
            Some(cause) => format!("restoring the pre-apply snapshot ({})", cause.as_str()),
            None => "restoring the snapshot of the run".to_string(),
        }],
        ApplyEvent::LiveChangesDiscarded { count, paths } => vec![format!(
            "going ahead over {count} live change(s) made after the run: {}",
            paths.join(", ")
        )],
        ApplyEvent::Restored => vec!["snapshot restored".to_string()],
        ApplyEvent::Cleared => {
            vec!["interrupted run removed: it had changed nothing".to_string()]
        }
        ApplyEvent::InterruptedRun {
            phase,
            action,
            hashes,
        } => vec![format!(
            "interrupted run found (journal phase {phase}, {} touched path(s)): recovery will {action}",
            hashes.len()
        )],
        ApplyEvent::BackupSampled { last_sync } => vec![match last_sync {
            Some(at) => format!("backup node sampled (lastSyncTimestamp {at})"),
            None => "backup node sampled (never synced)".to_string(),
        }],
        ApplyEvent::BackupWaitStarted { budget_s } => {
            vec![format!(
                "waiting up to {budget_s} s for the backup node to converge"
            )]
        }
        ApplyEvent::BackupPoll {
            peer_connected,
            sync_pending,
            advanced,
        } => vec![format!(
            "backup node: peer_connected={peer_connected} sync_pending={sync_pending} \
             advanced={advanced}"
        )],
        ApplyEvent::BackupResync { ok, code } => vec![match code {
            Some(code) => {
                format!("backup not converged: sent one resync to the master (failed: {code})")
            }
            None => format!("backup not converged: sent one resync to the master (ok={ok})"),
        }],
        ApplyEvent::BackupVerdict { converged, reason } => vec![match reason {
            Some(reason) => format!("backup node did not converge ({reason})"),
            None => format!("backup node converged={converged}"),
        }],
        ApplyEvent::Failed { code } => vec![format!("failed: {code}")],
    }
}

fn render_lint_human(result: &LintResult) {
    println!(
        "lint: {} issue(s), child exit {}",
        result.issues_found,
        result
            .child_exit_code
            .map_or("signal".to_string(), |code| code.to_string())
    );
    if let Some(report) = &result.report
        && let Some(summary) = report.get("summary")
    {
        let compact = serde_json::to_string(summary).unwrap_or_default();
        println!("summary: {compact}");
    } else {
        println!("(no JSON report parsed — stdout rides the JSON data)");
    }
    if !result.stderr_preview.is_empty() {
        for line in result.stderr_preview.lines() {
            println!("{line}");
        }
    }
}

/// stdout block, `result:` line, `elapsed:` line).
fn render_script_run_human(result: &ScriptRunResult) {
    println!("stdout:");
    print!("{}", result.stdout);
    if !result.stdout.is_empty() && !result.stdout.ends_with('\n') {
        println!();
    }
    println!("result: {}", result.result);
    println!("elapsed: {} ms", result.elapsed_ms);
}

/// The SPECIAL-MODE banner — EVERY `ign jvm` human render leads with
/// it on STDERR (stdout stays the pipeable report; the pipe never
/// swallows the caution — the tags-export warnings precedent).
/// `pub(crate)` so the `--follow` loop prints it exactly once up
/// front (the per-window body is the streaming part).
pub(crate) fn render_jvm_banner() {
    eprintln!("================================================================================");
    eprintln!("!! JVM PROFILING — ACTIVE GATEWAY INSTRUMENTATION — NOT A ROUTINE DIAGNOSTIC !!");
    eprintln!("================================================================================");
    eprintln!(
        "warning: {}",
        ignition_core::actions::jvm::PRODUCTION_WARNING
    );
}

/// `ign jvm sample` human shape: banner (stderr), then the window
/// body (the one-shot verb = banner + ONE window).
fn render_jvm_sample_human(result: &ignition_core::actions::jvm::JvmSampleResult) {
    render_jvm_banner();
    render_jvm_sample_window(result);
}

/// ONE sampling window's human body — the `--follow` loop's
/// per-window render (banner-free; the loop owns the banner and the
/// profile header). `pub(crate)` for the follow loop.
pub(crate) fn render_jvm_sample_window(result: &ignition_core::actions::jvm::JvmSampleResult) {
    println!(
        "sampled {} times over a {}s window (wall {} ms — the {}ms interval rides on \
         dump cost; {} thread stacks observed, peak {} live)",
        result.samples,
        result.duration_secs,
        result.wall_ms,
        result.interval_ms,
        result.observations,
        result.thread_peak
    );
    println!();
    println!("hot methods (self):");
    if result.hot_methods.is_empty() {
        println!("  (no stacks captured)");
    }
    for method in &result.hot_methods {
        println!(
            "  {:>5.1}%  {:>6}  {}",
            method.pct, method.count, method.frame
        );
    }
    println!();
    println!("heaviest stacks:");
    for stack in result.top_stacks.iter().take(10) {
        println!("  {:>5.1}%  {:>6}  {}", stack.pct, stack.count, stack.stack);
    }
    if result.top_stacks.len() > 10 {
        println!(
            "  … {} more stacks in the JSON output / folded sidecar",
            result.top_stacks.len() - 10
        );
    }
}

/// `ign jvm jfr start` human shape: banner + the recording's terms +
/// the cleanup path named (the forgetfulness guard is a feature —
/// say it).
fn render_jvm_jfr_start_human(result: &ignition_core::actions::jvm::JvmJfrStartResult) {
    render_jvm_banner();
    println!(
        "started flight recording '{}' ({}s, settings={}) — memory-buffered, auto-stops at the deadline",
        result.name, result.duration_secs, result.settings
    );
    if !result.detail.is_empty() {
        println!("jfr: {}", result.detail.trim());
    }
    println!("fetch + clean up with: ign jvm jfr stop   (check: ign jvm jfr status)");
}

/// `ign jvm jfr status` human shape: banner + the JDK's verbatim
/// recording list + an explicit marker for OUR recording.
fn render_jvm_jfr_status_human(result: &ignition_core::actions::jvm::JvmJfrStatusResult) {
    render_jvm_banner();
    println!(
        "ign-cli recording: {}",
        if result.active { "ACTIVE" } else { "none" }
    );
    println!("recordings (jfrCheck verbatim):");
    for line in result.recordings.lines() {
        println!("  {line}");
    }
}

/// `ign jvm jfr stop` human shape: banner + the fetch outcome — an
/// over-cap dump is a loud IN-PLACE report, never a silent truncate.
fn render_jvm_jfr_stop_human(result: &ignition_core::actions::jvm::JvmJfrStopResult) {
    render_jvm_banner();
    println!("stopped flight recording '{}'", result.name);
    if result.fetched {
        println!(
            "wrote {} ({} bytes)",
            result.file.as_deref().unwrap_or_default(),
            result.bytes
        );
        println!(
            "gateway-side {}: {}",
            result.remote_file,
            if result.remote_deleted {
                "deleted"
            } else {
                "NOT deleted — remove it manually"
            }
        );
    } else {
        eprintln!(
            "dump is {} bytes — over the 32 MiB fetch cap; LEFT ON THE GATEWAY at {}",
            result.bytes, result.remote_file
        );
        eprintln!("retrieve it manually and delete it — it holds gateway memory contents");
    }
}

/// `ign testing run` human shape (QUICK-p0g): discover prints one
/// module per line plus a count; a run prints the counts summary and
/// the verdict. The verdict line is explicit because the exit code
/// alone is invisible to someone reading a terminal.
fn render_testing_run_human(result: &TestingRunResult) {
    if result.mode == "discover" {
        for module in &result.modules {
            println!("{module}");
        }
        println!("{} module(s) discovered", result.count);
        return;
    }
    println!(
        "passed: {}  failed: {}  skipped: {}  errors: {}  (total {}, {} ms)",
        result.passed,
        result.failed,
        result.skipped,
        result.errors,
        result.total,
        result.duration_ms
    );
    println!(
        "verdict: {}",
        result.verdict.as_deref().unwrap_or("unknown")
    );
    // The rendered report (--format junit|text) follows the summary:
    // the counts line is the verdict at a glance, the report is the
    // detail a CI reporter or a human wants after it.
    if !result.report.is_empty() {
        println!("{}", result.report);
    }
}

/// `ign api call` human shape: one verdict line, then the body — the
/// body IS the answer (a table is meaningless for arbitrary gateway
/// shapes), so it prints pretty-printed. Display-only prettifying:
/// the JSON envelope's `data.result.data` stays gateway-verbatim
/// (RawValue passthrough — the README's documented contract
/// exception); a body that somehow fails to re-parse prints verbatim.
fn render_api_call_human(result: &ApiCallOutcome) {
    println!(
        "api call → {} {} (HTTP {})",
        result.method, result.path, result.result.status
    );
    let raw = result.result.data.get();
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(value) => match serde_json::to_string_pretty(&value) {
            Ok(pretty) => println!("{pretty}"),
            Err(_) => println!("{raw}"),
        },
        // Unreachable by construction (RawValue::from_string already
        // validated the JSON at the client boundary) — degrade to the
        // raw text rather than hiding the answer.
        Err(_) => println!("{raw}"),
    }
}

/// `ign license status` human shape (09-04): the trial
/// mode/countdown line (the mode lives on the trial companion —
/// capture fact), then per-hardware-key item rows
/// (`name  title  version`).
fn render_license_status_human(result: &LicenseStatusResult) {
    let trial = &result.trial;
    let countdown = if trial.expired {
        "expired".to_string()
    } else {
        format!(
            "{} remaining",
            humanize_duration_ms(trial.trial_seconds_left * 1000)
        )
    };
    println!("license: {}, {}", trial.license_mode, countdown);

    let license = &result.license;
    if license.hardware.is_empty() {
        println!("hardware: (no entries)");
    }
    for entry in &license.hardware {
        let key = entry.key.as_deref().unwrap_or("-");
        println!("{key}: {} item(s)", entry.items.len());
        for item in &entry.items {
            println!(
                "  {}  {}  {}",
                item.name.as_deref().unwrap_or("-"),
                item.title.as_deref().unwrap_or("-"),
                item.version.as_deref().unwrap_or("-"),
            );
        }
    }
}

/// `ign redundancy status` human shape (09-04): role/peer/
/// project-state/sync rows, then uptime + last-sync with the units
/// AS CAPTURED (uptime = ms since gateway start, wall-clock-proven;
/// lastSyncTimestamp = the -1 never-synced sentinel on fresh rigs, and
/// epoch-ms otherwise, proven by block C-S3 of 20-LIVE-CAPTURES.md).
fn render_redundancy_status_human(result: &RedundancyStatusResult) {
    let status = &result.status;
    println!("role: {}", status.role);
    if let Some(state) = &status.project_state {
        println!("project state: {state}");
    }
    if let Some(level) = &status.activity_level {
        println!("activity: {level}");
    }
    match &status.peer_id {
        Some(peer) => println!(
            "peer: {} ({})",
            peer,
            if status.peer_connected {
                "connected"
            } else {
                "disconnected"
            }
        ),
        None => println!("peer: none"),
    }
    println!(
        "config access: {}  sync pending: {}  failover pending: {}",
        if status.has_config_access {
            "yes"
        } else {
            "no"
        },
        status.sync_pending,
        status.failover_pending
    );
    if let Some(uptime) = status.uptime {
        println!(
            "uptime: {} (ms since gateway start)",
            humanize_duration_ms(uptime)
        );
    }
    match status.last_sync_epoch_ms() {
        Some(ms) => println!("last sync: {ms} epoch-ms"),
        None => println!("last sync: never (-1 sentinel)"),
    }
    if let Some(report) = &result.active_node {
        println!(
            "peer ({}): role {}, activity {}",
            report.peer_profile,
            report.peer_role,
            report.peer.activity_level.as_deref().unwrap_or("unknown")
        );
        match report.active {
            "this" => println!("active node: this ({})", report.this_role),
            "peer" => println!("active node: peer ({})", report.peer_role),
            "both" => println!("active node: both report Active (split-brain)"),
            _ => println!("active node: neither reports Active"),
        }
    }
}

/// `ign gan status` human shape (09-04): connections + remote
/// gateways, then the in/out byte rates (the fresh-rig capture is the
/// zero-connection canonical shape — zeros are healthy data).
fn render_gan_status_human(result: &GanStatusResult) {
    let gan = &result.status;
    println!(
        "connections: {}/{} running  remote gateways: {}",
        gan.running_connections, gan.total_connections, gan.remote_gateways
    );
    println!(
        "byte rate in {:.0} B/s  out {:.0} B/s",
        gan.incoming_byte_rate, gan.outgoing_byte_rate
    );
}

/// `ign diagnostics bundle generate|status|wait` human shape (09-05):
/// ONE status line carrying the CAPTURED vocabulary verbatim plus the
/// byte size when `Valid` (absent while generating — the key is
/// missing on the wire, not zero).
fn render_bundle_status_line(verb: &str, wire: &BundleStatusWire) {
    match wire.file_size {
        Some(bytes) => println!("bundle {verb}: {} ({bytes} bytes)", wire.state),
        None => println!("bundle {verb}: {}", wire.state),
    }
}

/// `ign diagnostics bundle download` human shape (09-05) — the
/// logs-download line: file + bytes.
fn render_bundle_download_human(result: &BundleDownloadResult) {
    println!("wrote {} ({} bytes)", result.file, result.bytes);
}

/// `ign eam tasks <NAME>` human shape — the definition pretty-printed
/// with the scheduled state beside it.
fn render_eam_task_detail_human(result: &EamTaskDetailResult) {
    println!(
        "{}  state={}",
        result.name,
        result
            .state
            .get("currentState")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("-")
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&result.definition).unwrap_or_default()
    );
}

/// `ign rig trial status` human lines: the license banner first (the
/// `ign status` banner style — mode + countdown), then the cross-check
/// line, warnings last. An expired trial leads with EXPIRED.
fn render_trial_status_human(result: &TrialStatusResult) {
    let banner = if result.expired {
        "trial EXPIRED".to_string()
    } else {
        format!(
            "trial active, {} remaining",
            humanize_duration_ms(result.trial_remaining_s * 1000)
        )
    };
    println!(
        "license: {} ({}), {}",
        result.license_mode, result.trial_state, banner
    );
    let expire = match result.banners.expire_time_ms {
        Some(ms) => iso_utc(ms),
        None => "-".to_string(),
    };
    println!(
        "banners: severity {}, expires {}, cross-check {}",
        result.banners.severity.as_deref().unwrap_or("-"),
        expire,
        if result.banners.active {
            "active"
        } else {
            "inactive"
        }
    );
    for warning in &result.warnings {
        println!("warning: {warning}");
    }
}

/// `ign rig trial reset` human line: the mechanism that landed + the
/// before/after flip + the fresh countdown.
fn render_trial_reset_human(result: &TrialResetResult) {
    println!(
        "trial reset via {} — expired {} → {}, {} remaining ({})",
        result.mechanism,
        result.expired_before,
        result.expired_after,
        humanize_duration_ms(result.trial_remaining_s * 1000),
        result.rig_url
    );
}

/// `ign webdev deploy` human lines: the routes + the import outcome.
/// The scriptExec secret NEVER prints — only its lifecycle state
/// (generated/stored or reused).
fn render_webdev_deploy_human(result: &WebdevDeployResult) {
    println!(
        "deployed {} routes to project {} (overwrite import)",
        result.routes.len(),
        result.project
    );
    println!("routes: {}", result.routes.join(", "));
    if result.script_exec {
        if result.secret_rotated {
            println!(
                "scriptExec: deployed (secret generated — stored in the profile config at 0600)"
            );
        } else {
            println!("scriptExec: deployed (reusing the stored profile secret)");
        }
    }
    println!(
        "import: {}",
        serde_json::to_string(&result.import).unwrap_or_else(|_| "{}".to_string())
    );
    for warning in &result.warnings {
        println!("warning: {warning}");
    }
}

/// `ign webdev status` human lines: one row per route plus the ok
/// summary — a READ (degradation is data, the doctor precedent; the
/// ok=false summary names the fix).
fn render_webdev_status_human(result: &WebdevStatusResult) {
    for row in &result.routes {
        println!(
            "{:<12} {:<16} {}",
            row.route,
            route_status_word(row.status),
            row.deployed_version.as_deref().unwrap_or("-")
        );
    }
    if result.ok {
        println!("ok: all always-on routes present with matching versions");
    } else {
        println!("degraded: run `ign webdev deploy` to install/refresh the routes");
    }
}

/// The status word — exactly the serialized snake_case value (agents
/// and humans read the same vocabulary).
fn route_status_word(status: ignition_core::actions::webdev::RouteStatus) -> &'static str {
    use ignition_core::actions::webdev::RouteStatus;
    match status {
        RouteStatus::Present => "present",
        RouteStatus::Absent => "absent",
        RouteStatus::Unlicensed => "unlicensed",
        RouteStatus::AuthGated => "auth_gated",
        RouteStatus::SecretMismatch => "secret_mismatch",
        RouteStatus::VersionMismatch => "version_mismatch",
        RouteStatus::NotConfigured => "not_configured",
    }
}

/// `ign tags provider list` human table: name / enabled / tags /
/// health, the managed marker trailing (the native seam's healthy
/// data — tag counts the route can't offer).
fn render_tag_providers_human(result: &TagProvidersResult) {
    println!("{:<20} {:<8} {:>5}  health", "name", "enabled", "tags");
    for provider in &result.providers {
        let tags = provider
            .tag_count
            .map(|count| count.to_string())
            .unwrap_or_else(|| "-".to_string());
        let health = provider.health.as_deref().unwrap_or("-");
        let managed = if provider.managed { "  (managed)" } else { "" };
        println!(
            "{:<20} {:<8} {:>5}  {}{}",
            provider.name, provider.enabled, tags, health, managed
        );
    }
}

/// Tree depth from a bracket-qualified fullPath: the leading
/// `[provider]` segment is depth 0; each following segment (split on
/// `/`, the first riding DIRECTLY after the bracket with no slash)
/// adds one.
fn browse_depth(path: &str) -> usize {
    match path.find(']') {
        Some(close) => {
            let rest = &path[close + 1..];
            if rest.is_empty() {
                0
            } else {
                1 + rest.matches('/').count()
            }
        }
        // Unbracketed paths (defensive): segments by slash.
        None => path.matches('/').count(),
    }
}

/// `ign tags browse` human mode: an INDENTED TREE derived from
/// fullPath nesting (providers at the root) with tagType badges (+
/// dataType where present). JSON mode keeps the stable flat list —
/// agents get the flat shape, humans get the hierarchy.
fn render_tags_browse_human(result: &TagsBrowseResult) {
    let root = if result.path.is_empty() {
        "root".to_string()
    } else {
        result.path.clone()
    };
    match &result.filter {
        Some(filter) => println!("browsing {root} (filter: {filter})"),
        None => println!("browsing {root}"),
    }
    print_browse_tree(&result.entries);
}

/// `ign tags browse --from-export` human mode: the SAME tree over
/// the offline rows, headed by the export's origin (07-04 — zero
/// new render surface: the tree loop is the shared helper).
fn render_tags_browse_from_export_human(result: &TagBrowseFromExportResult) {
    println!("browsing export {}", result.origin);
    print_browse_tree(&result.entries);
}

/// The shared indented-tree loop (browse_depth derives nesting from
/// the bracketed fullPath).
fn print_browse_tree(entries: &[BrowseRow]) {
    for entry in entries {
        let depth = browse_depth(&entry.path);
        let data_type = entry.data_type.as_deref().unwrap_or_default();
        let badge = if data_type.is_empty() {
            entry.tag_type.clone()
        } else {
            format!("{} {}", entry.tag_type, data_type)
        };
        println!("{}{}  {}", "  ".repeat(depth), entry.name, badge);
    }
}

/// `ign tags read` human rows: path / value / quality / timestamp,
/// aligned (the verbatim passthrough — quality strings carry their
/// own detail and are never re-parsed).
fn render_tags_read_human(result: &TagsReadResult) {
    for row in &result.results {
        let value = serde_json::to_string(&row.value).unwrap_or_default();
        println!(
            "{}  =  {}  [{}]  {}",
            row.path, value, row.quality, row.timestamp
        );
    }
}

/// `ign tags config get` human mode: the path + tagType header then
/// the config as PRETTY JSON (agents and humans both want the
/// object — the stringified re-parse already applied upstream).
/// TAGS-13: when the config carries history-binding keys, an
/// additive `history:` block follows (captured field names only —
/// the 13-01 field-set table); absence of history keys renders
/// BYTE-IDENTICAL to the pre-TAGS-13 shape (the pinned contract).
fn render_tags_config_get_human(result: &TagsConfigGetResult) {
    let tag_type = result.tag_type.as_deref().unwrap_or("-");
    println!("{}  {}", result.path, tag_type);
    let pretty = serde_json::to_string_pretty(&result.config).unwrap_or_default();
    println!("{pretty}");
    if let Some(summary) = history_summary(&result.config) {
        println!("history:");
        if let Some(enabled) = summary.enabled {
            println!("  enabled: {enabled}");
        }
        if let Some(provider) = &summary.provider {
            println!("  provider: {provider}");
        }
        if let Some(sample_mode) = &summary.sample_mode {
            println!("  sample mode: {sample_mode}");
        }
        if let Some(group) = &summary.historical_group {
            println!("  historical group: {group}");
        }
    }
}

/// `ign tags udt types` human mode: the provider header then one
/// name + tagType row per type.
fn render_tags_udt_types_human(result: &TagsUdtTypesResult) {
    println!("provider {}", result.provider);
    for row in &result.types {
        println!("{}  {}", row.name, row.tag_type);
    }
}

/// `ign tags udt def` human mode: the `_types_` path header then
/// the recursive definition as PRETTY JSON.
fn render_tags_udt_def_human(result: &TagsUdtDefResult) {
    println!("[{}]_types_/{}", result.provider, result.name);
    let pretty = serde_json::to_string_pretty(&result.definition).unwrap_or_default();
    println!("{pretty}");
}

/// `ign tags export` human mode: the artifact line (stdout-mode
/// exports are intercepted in render_ok — the payload already
/// printed). json keeps the pre-11-05 line byte-identical; xml/csv
/// name the format, and csv adds the lossy-generation warnings on
/// stderr (warn-and-continue — never gated).
fn render_tags_export_human(result: &TagsExportResult) {
    let file = result.file.as_deref().unwrap_or("stdout");
    if result.format == "json" {
        println!(
            "exported {} path(s) → {} ({} tag(s))",
            result.paths.len(),
            file,
            result.tag_count
        );
    } else {
        println!(
            "exported {} path(s) → {} ({}, {} tag(s))",
            result.paths.len(),
            file,
            result.format,
            result.tag_count
        );
    }
    if let Some(report) = &result.loss_report {
        render_csv_loss_warnings(report);
    }
}

/// The csv-generation warnings (11-05): the command prints exactly
/// what was dropped or coerced on STDERR — generation is
/// warn-and-continue (exit 0), the structured twin rides
/// `data.loss_report`.
fn render_csv_loss_warnings(report: &LossReport) {
    if !report.dropped_keys.is_empty() {
        eprintln!(
            "warning: csv export dropped field(s): {}",
            report.dropped_keys.join(", ")
        );
    }
    for line in &report.coerced {
        eprintln!("warning: {line}");
    }
}

/// One dataset cell → display text: strings unquoted, null as
/// `null`, structured values as compact JSON (the t_stamp/quality
/// strings carry their own meaning — never re-parsed).
fn cell_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => "null".to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// The aligned columns/rows table shared by the history renderers
/// (alarms history + history query): header row, then rows padded to
/// the column widths (the LAST column rides unpadded — no trailing
/// whitespace).
fn render_aligned_columns(columns: &[String], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = columns.iter().map(String::len).collect();
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            widths[idx] = widths[idx].max(cell.len());
        }
    }
    let header: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(idx, name)| {
            if idx + 1 == columns.len() {
                name.clone()
            } else {
                format!("{:<width$}", name, width = widths[idx])
            }
        })
        .collect();
    println!("{}", header.join("  "));
    for row in rows {
        let line: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(idx, cell)| {
                if idx + 1 == row.len() {
                    cell.clone()
                } else {
                    format!("{:<width$}", cell, width = widths[idx])
                }
            })
            .collect();
        println!("{}", line.join("  "));
    }
}

/// `ign tags alarms active` human table: the FULL eventId (the
/// UUID VERBATIM — what `tags alarms ack` accepts as a copy-paste
/// input; short prefixes also ack via expansion, but the table
/// prints the canonical form), source, state, priority, name.
fn render_tags_alarms_active_human(result: &TagsAlarmsActiveResult) {
    println!(
        "{:<38} {:<44} {:<24} {:<8} name",
        "eventId", "source", "state", "priority"
    );
    for alarm in &result.alarms {
        let name = alarm.name.as_deref().unwrap_or("-");
        println!(
            "{:<38} {:<44} {:<24} {:<8} {}",
            alarm.event_id, alarm.source, alarm.state, alarm.priority, name
        );
    }
}

/// `ign tags alarms history` human mode: the journal dataset as an
/// aligned table (the wire shape is journal-dataset-dependent — the
/// header IS the column list) + the row count.
fn render_tags_alarms_history_human(result: &TagsAlarmsHistoryResult) {
    let rows: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| {
            result
                .columns
                .iter()
                .map(|column| cell_text(&row[column]))
                .collect()
        })
        .collect();
    render_aligned_columns(&result.columns, &rows);
    println!("{} row(s)", result.count);
}

/// `ign tags alarms ack` human mode: the honest count + the
/// unacknowledged remainder (the route's own return).
fn render_tags_alarms_ack_human(result: &TagsAlarmsAckResult) {
    if result.unacknowledged.is_empty() {
        println!("acknowledged {} alarm(s)", result.acknowledged);
    } else {
        println!(
            "acknowledged {} alarm(s); unacknowledged: {}",
            result.acknowledged,
            result.unacknowledged.join(", ")
        );
    }
}

/// `ign tags history query` human mode: the dataset as an aligned
/// table — `t_stamp` first (preserved EXACTLY), one column per tag
/// path — + the row count.
fn render_tags_history_query_human(result: &TagsHistoryQueryResult) {
    let rows: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| row.iter().map(cell_text).collect())
        .collect();
    render_aligned_columns(&result.columns, &rows);
    println!("{} row(s)", result.row_count);
}

/// `ign rig status` human table: identity header, one row per service
/// (`service  state  health  published->target/proto`), volumes, and
/// the ports occupancy line — a down rig prints its emptiness as data
/// (exit 0).
fn render_rig_status_human(result: &RigStatusResult) {
    println!("rig {} ({})", result.rig, result.compose_file);
    for service in &result.services {
        let health = service.health.as_deref().unwrap_or("-");
        let ports = if service.publishers.is_empty() {
            "-".to_string()
        } else {
            service
                .publishers
                .iter()
                .map(|publisher| {
                    let protocol = publisher.protocol.as_deref().unwrap_or("tcp");
                    match (publisher.published_port, publisher.target_port) {
                        (Some(published), Some(target)) => {
                            format!("{published}\u{2192}{target}/{protocol}")
                        }
                        (Some(published), None) => format!("{published}/{protocol}"),
                        _ => "-".to_string(),
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!(
            "{:<16} {:<8} {:<9} {}",
            service.name, service.state, health, ports
        );
    }
    if result.services.is_empty() {
        println!("(no running services — rig is down)");
    }
    let volumes = if result.volumes.is_empty() {
        "-".to_string()
    } else {
        result.volumes.join(", ")
    };
    println!("volumes: {volumes}");
    println!(
        "ports {}",
        if result.ports_free { "free" } else { "in use" }
    );
}

/// Epoch milliseconds → an ISO-8601 UTC string
/// (`2026-08-22T03:07:40.123Z`), zero timezone machinery: the
/// civil-from-days algorithm (Howard Hinnant) over the well-known
/// shift; deterministic across machines.
fn iso_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let time_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = time_of_day / 3600;
    let minute = (time_of_day % 3600) / 60;
    let second = time_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Days since 1970-01-01 → (year, month, day) — Howard Hinnant's
/// `civil_from_days`, the standard compact conversion.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // day of era [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // year of era
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year [0, 365]
    let mp = (5 * doy + 2) / 153; // month index [0, 11] from March
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // day of month [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // month [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Milliseconds → compact human duration with the two most significant
/// non-zero units ("3d 4h", "1h 56m", "5m 38s", "12s"); "0s" when empty.
fn humanize_duration_ms(ms: i64) -> String {
    let total_s = ms / 1000;
    let units = [
        (total_s / 86400, "d"),
        ((total_s % 86400) / 3600, "h"),
        ((total_s % 3600) / 60, "m"),
        (total_s % 60, "s"),
    ];
    let mut parts = units
        .iter()
        .filter(|(value, _)| *value > 0)
        .map(|(value, unit)| format!("{value}{unit}"));
    match (parts.next(), parts.next()) {
        (Some(first), Some(second)) => format!("{first} {second}"),
        (Some(first), None) => first,
        (None, _) => "0s".to_string(),
    }
}

/// Bytes → compact human size (binary units, at most one decimal, none
/// when whole: "338MB", "322.5MB", "1GB", "11.4GB").
fn human_bytes(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value.fract() == 0.0 {
        format!("{value:.0}{}", UNITS[unit])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::{
        civil_from_days, connection_line, delete_route_line, deploy_projects_human_lines,
        describe_apply_event, describe_projects_event, device_rows, escape_control,
        escape_error_text, iso_utc, orphan_lines, release_drift_line,
    };
    use ignition_core::client::connections::{GatewayConnection, GatewayDevice};
    use ignition_core::deploy::apply::{ApplyEvent, RollbackCause};
    use ignition_core::rig::OrphanedModule;

    /// 23-13: every engine event has a progress line, the new ones from
    /// 23-07 (preflight), 23-09 (gwbk), 23-11 (rollback) and 23-12 (journal
    /// recovery) included, and the staging notice follows the backup step
    /// with the file count of the run.
    #[test]
    fn apply_events_render_progress_lines() {
        let one = |e: &ApplyEvent| -> String {
            let lines = describe_apply_event(e, 7);
            assert!(!lines.is_empty(), "{e:?} has a line");
            lines.join(" | ")
        };
        assert!(one(&ApplyEvent::GwbkSkipped).contains("backup skipped"));
        let downloaded = one(&ApplyEvent::GwbkDownloaded { bytes: 4096 });
        assert!(
            downloaded.contains("backup taken (4096 bytes)"),
            "{downloaded}"
        );
        assert!(downloaded.contains("staging 7 file(s)"), "{downloaded}");
        assert!(
            one(&ApplyEvent::PreflightChecks {
                checks: vec![("hold_budget".into(), "fail".into())]
            })
            .contains("hold_budget=fail")
        );
        assert!(one(&ApplyEvent::DesignersPoll { open: 2 }).contains("2 open"));
        assert!(
            one(&ApplyEvent::RestoreStarted {
                cause: Some(RollbackCause::VerifyFailed)
            })
            .contains("verify_failed")
        );
        assert!(one(&ApplyEvent::RestoreStarted { cause: None }).contains("snapshot of the run"));
        assert!(one(&ApplyEvent::Cleared).contains("changed nothing"));
        assert!(
            one(&ApplyEvent::InterruptedRun {
                phase: "written",
                action: "restore",
                hashes: Default::default()
            })
            .contains("recovery will restore")
        );
        assert!(
            one(&ApplyEvent::CommitInterrupted { code: "x".into() })
                .contains("ign deploy rollback --run")
        );
    }

    fn orphan(id: &str, gateway: &str) -> OrphanedModule {
        OrphanedModule {
            id: id.to_string(),
            gateway_module_id: gateway.to_string(),
            remove_with: format!("ign rig module uninstall {id} --yes"),
        }
    }

    /// A routine `rig up` must print nothing about orphans.
    #[test]
    fn no_orphans_render_no_lines() {
        assert!(orphan_lines(&[]).is_empty());
    }

    /// Each orphan is one line that names the module, the gateway id
    /// and — the point of the report — the command that removes it.
    #[test]
    fn each_orphan_renders_a_line_naming_the_removal_command() {
        let lines = orphan_lines(&[
            orphan("git", "com.axone_io.ignition.git"),
            orphan("project-scan-endpoint", "com.example.scan"),
        ]);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("git (com.axone_io.ignition.git)"));
        assert!(lines[0].contains("ign rig module uninstall git --yes"));
        assert!(lines[1].contains("ign rig module uninstall project-scan-endpoint --yes"));
        assert!(!lines[0].contains("scan"), "lines do not bleed together");
    }

    /// Known instants: the epoch, a recent date, a pre-epoch value
    /// (negative ms must still render, via euclidean division), and
    /// leap-day handling.
    #[test]
    fn iso_utc_known_instants() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc(1_787_346_747_022), "2026-08-21T21:12:27.022Z");
        assert_eq!(iso_utc(1_709_164_800_000), "2024-02-29T00:00:00.000Z");
        assert_eq!(iso_utc(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(iso_utc(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    /// The epoch and a handful of dates round-trip through the civil
    /// conversion.
    #[test]
    fn civil_from_days_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    /// THE withholding pin (QUICK-tg4, threat T-tg4-01). `ign session
    /// login`'s human path renders a LIVE credential's metadata; a
    /// future edit that "helpfully" prints the cookie value or the CSRF
    /// token must fail CI rather than ship. This is the whole reason
    /// the render is a pure function (D5) — `println!` cannot be read
    /// by a test, so the discipline would otherwise be unenforceable.
    #[test]
    fn session_login_human_lines_withhold_the_session_material() {
        use ignition_core::actions::login::{SessionLoginResult, storage_state_for};
        use ignition_core::client::idp::GatewaySession;

        const SECRET_COOKIE: &str = "SESSION-VALUE-MUST-NOT-APPEAR";
        const SECRET_CSRF: &str = "CSRF-TOKEN-MUST-NOT-APPEAR";
        let session = GatewaySession {
            cookie_name: "webui-sid-1766878194".into(),
            cookie_value: SECRET_COOKIE.into(),
            csrf_token: SECRET_CSRF.into(),
        };
        let result = SessionLoginResult {
            cookie_name: session.cookie_name.clone(),
            cookie_value: session.cookie_value.clone(),
            csrf_token: session.csrf_token.clone(),
            gateway_url: "http://localhost:9088".into(),
            storage_state: storage_state_for(&session, "http://localhost:9088").unwrap(),
        };

        let rendered = super::session_login_human_lines(&result).join("\n");

        assert!(
            rendered.contains("webui-sid-1766878194"),
            "the cookie NAME is shown: {rendered}"
        );
        assert!(
            rendered.contains("http://localhost:9088"),
            "the gateway URL is shown: {rendered}"
        );
        assert!(
            !rendered.contains(SECRET_COOKIE),
            "the cookie VALUE leaked into the human render: {rendered}"
        );
        assert!(
            !rendered.contains(SECRET_CSRF),
            "the CSRF token leaked into the human render: {rendered}"
        );
        assert!(
            rendered.contains("--json"),
            "the render points at where the material lives: {rendered}"
        );
    }

    fn projects_result() -> ignition_core::actions::deploy_projects::DeployProjectsResult {
        use ignition_core::actions::deploy_projects::{DeployProjectsResult, ProjectOutcome};
        use ignition_core::deploy::projects::{MemberDelta, ProjectAction};
        DeployProjectsResult {
            env: "dev".into(),
            gateway: "gw".into(),
            project: "App".into(),
            release: "v1".into(),
            check: true,
            action: ProjectAction::Import,
            would_change: true,
            artifact_sha256: "a".repeat(64),
            live_sha256: None,
            members: MemberDelta::default(),
            removed: Vec::new(),
            removed_count: 0,
            excluded: Vec::new(),
            excluded_count: 0,
            unmanaged: Vec::new(),
            unmanaged_count: 0,
            parent: None,
            previous_release: None,
            recorded_sha256: None,
            live_matches_last_deploy: None,
            release_drift: ignition_core::deploy::release_drift::ReleaseDriftReport::not_checked(
                "no_release_record",
                None,
            ),
            allow_downgrade: false,
            allow_first_change: None,
            warnings: Vec::new(),
            run_id: None,
            run_dir: None,
            record_written: false,
            restore_command: None,
            children: Vec::new(),
            missing_tags: Some(Vec::new()),
            missing_tags_count: Some(0),
            missing_tags_unknown_providers: Some(Vec::new()),
            missing_tags_unknown_providers_count: Some(0),
            missing_tags_unavailable: None,
            missing_tags_limit: ignition_core::deploy::project_tags::MISSING_TAGS_LIMIT,
            tags: None,
            git: None,
            outcome: ProjectOutcome::Checked,
            ok: true,
            slug: None,
        }
    }

    #[test]
    fn escape_control_writes_controls_out_and_keeps_the_rest() {
        assert_eq!(escape_control("a\u{1b}[31mb"), "a\\u{1b}[31mb");
        assert_eq!(escape_control("tab\there\r\n"), "tab\\there\\r\\n");
        assert_eq!(escape_control("csi\u{9b}x"), "csi\\u{9b}x");
        assert_eq!(
            escape_control("caf\u{e9} \u{4e2d}/x.py"),
            "caf\u{e9} \u{4e2d}/x.py"
        );
    }

    /// Device name, driver and message are gateway-supplied: ESC, newline
    /// and carriage return in any of them must reach the terminal as text,
    /// and the rest of the row (enabled, healthy) is untouched.
    #[test]
    fn device_rows_escape_control_characters_in_name_driver_and_message() {
        let device = GatewayDevice {
            name: "Dev\u{1b}[2Jice\nA".into(),
            description: None,
            enabled: true,
            driver: Some("Logix\rDriver\u{1b}[31m".into()),
            healthchecks: serde_json::json!({"status": {"result": {
                "healthy": false,
                "message": "Connecting\u{1b}[H\r\nforged  true"
            }}}),
        };
        let rows = device_rows(&[device]);
        assert_eq!(
            rows,
            vec![vec![
                "Dev\\u{1b}[2Jice\\nA".to_string(),
                "Logix\\rDriver\\u{1b}[31m".to_string(),
                "true".to_string(),
                "false".to_string(),
                "Connecting\\u{1b}[H\\r\\nforged  true".to_string(),
            ]]
        );
        for cell in &rows[0] {
            assert!(
                !cell.chars().any(char::is_control),
                "raw control character in cell {cell:?}"
            );
        }
    }

    /// Missing driver / healthchecks render as `-` / `unknown`, never as a
    /// healthy device.
    #[test]
    fn device_rows_mark_missing_health_unknown_and_missing_text_dash() {
        let device = GatewayDevice {
            name: "Device-C".into(),
            description: None,
            enabled: false,
            driver: None,
            healthchecks: serde_json::Value::Null,
        };
        assert_eq!(
            device_rows(&[device]),
            vec![vec!["Device-C", "-", "false", "unknown", "-"]]
        );
    }

    /// The database/OPC rows share the device fix: a control character in a
    /// connection name is written out, a plain name is unchanged.
    #[test]
    fn connection_line_escapes_the_name_and_keeps_plain_names() {
        let mut connection = GatewayConnection {
            name: "My\u{1b}[2JPostgres\r\nforged  true".into(),
            enabled: true,
            healthchecks: serde_json::json!({"jdbc": "FAIR"}),
            extra: Default::default(),
        };
        let line = connection_line(&connection);
        assert_eq!(
            line,
            "My\\u{1b}[2JPostgres\\r\\nforged  true  true  {\"jdbc\":\"FAIR\"}"
        );
        assert!(!line.chars().any(char::is_control));

        connection.name = "MyPostgres".into();
        assert_eq!(
            connection_line(&connection),
            "MyPostgres  true  {\"jdbc\":\"FAIR\"}"
        );
    }

    /// An excluded name is a repo file name: an ESC byte in it must reach the
    /// terminal as text, never as a control sequence.
    #[test]
    fn error_text_escapes_controls_but_keeps_line_breaks() {
        assert_eq!(
            escape_error_text("link\u{1b}[2J is a symlink\nsecond line\r"),
            "link\\u{1b}[2J is a symlink\nsecond line\\r"
        );
    }

    #[test]
    fn owned_tags_print_per_provider_and_escaped() {
        use ignition_core::deploy::tag_plan::{ChangedTag, ProviderSummary, TagsReport};
        let mut result = projects_result();
        assert!(
            !deploy_projects_human_lines(&result)
                .iter()
                .any(|l| l.starts_with("owned tags")),
            "nothing for a project that owns no provider"
        );
        result.tags = Some(Box::new(TagsReport {
            providers: vec![ProviderSummary {
                provider: "PlantA".into(),
                added: 1,
                changed: 1,
                same: 4,
                drift: 22,
                recreated: 0,
                kept_values: 1,
                removed: 1,
                already_absent: 0,
                non_canonical: 1,
                first_change: false,
                record_only: false,
                record_run_id: Some("20261101T100000Z-ab12".into()),
            }],
            tags_sha256: "a".repeat(64),
            live_sha256: "b".repeat(64),
            added: vec!["[PlantA]Line1/Sp\u{1b}eed".to_string()],
            added_count: 1,
            changed: vec![ChangedTag {
                path: "[PlantA]Line1/Pump".into(),
                properties: vec!["parameters".into()],
                restart_likely: true,
            }],
            changed_count: 1,
            drift: (0..20).map(|i| format!("[PlantA]Old/T{i:02}")).collect(),
            drift_count: 22,
            warnings: vec!["no gateway-config manifest at gateways/g\u{1b}/manifest.yaml".into()],
            plan_sha256: "c".repeat(64),
            recreated: Vec::new(),
            recreated_count: 0,
            kept_values: vec!["[PlantA]Line1/Count".into()],
            kept_values_count: 1,
            removed: vec!["[PlantA]Line1/Gone\u{1b}".into()],
            removed_count: 1,
            already_absent: Vec::new(),
            already_absent_count: 0,
            non_canonical: vec![ignition_core::deploy::native_tags::NonCanonical {
                file: "tags/PlantA/Line1/Count.json".into(),
                reason: "trailing newline",
            }],
            non_canonical_count: 1,
            carried: vec!["[PlantA]Line1/Ca\u{1b}rry".into()],
            carried_count: 1,
            pruned: vec!["[PlantA]_types_/S/We\u{1b}igh".into()],
            pruned_count: 1,
            verify: Some(ignition_core::deploy::tag_plan::TagVerify {
                equal: true,
                settled: true,
                reads: 2,
                elapsed_s: 5.04,
                mismatches: Vec::new(),
                mismatches_count: 0,
            }),
            provider_settings: Vec::new(),
            groups: Vec::new(),
            rollback: None,
            journal: None,
            backup: None,
            delete_route: None,
            deleted: vec!["[PlantA]Line1/Del\u{1b}eted".into()],
            deleted_count: 4,
            undo_manual: vec!["[PlantA]Ne\u{1b}w".into()],
            undo_manual_count: 1,
            undo_candidates: Default::default(),
        }));
        let text = deploy_projects_human_lines(&result).join("\n");
        for needle in [
            "owned tags: 1 provider(s)",
            "  PlantA: 1 added, 1 changed, 4 same, 22 live-only (kept)",
            "  add [PlantA]Line1/Sp\\u{1b}eed",
            "  changed [PlantA]Line1/Pump (parameters; restart likely)",
            "  PlantA: 1 kept value(s), 1 removed, 0 already absent, 1 non-canonical file finding(s)",
            "  removed [PlantA]Line1/Gone\\u{1b} (deleted only with --allow-destructive)",
            "  deleted [PlantA]Line1/Del\\u{1b}eted",
            "  ... and 3 more deleted",
            "  deleted: 4 tag path(s) through the tag-delete route",
            "  1 created node(s) the automatic rollback cannot remove (needs --allow-manual-undo; \
             delete them by hand if the run rolls back)",
            "  manual undo [PlantA]Ne\\u{1b}w",
            "  1 shape-changed node(s) removed before their node's full body",
            "  pruned [PlantA]_types_/S/We\\u{1b}igh",
            "  carried [PlantA]Line1/Ca\\u{1b}rry (Overwrite with its live value)",
            "  verify: equal after 2 read(s) in 5.0 s",
            "  kept value [PlantA]Line1/Count",
            "  non-canonical tags/PlantA/Line1/Count.json (trailing newline)",
            "tags plan_sha256 cccc",
            "  live-only [PlantA]Old/T19",
            "  ... and 2 more live-only",
            "  warning: no gateway-config manifest at gateways/g\\u{1b}/manifest.yaml",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
    }

    #[test]
    fn excluded_names_with_control_characters_print_escaped() {
        let mut result = projects_result();
        result.excluded = vec!["tags/\u{1b}[2Jevil\u{7}.json".to_string(), "images/".into()];
        result.excluded_count = 2;
        let lines = deploy_projects_human_lines(&result);
        let text = lines.join("\n");
        assert!(
            text.contains("  tags/\\u{1b}[2Jevil\\u{7}.json"),
            "{text:?}"
        );
        assert!(text.contains("  images/"), "{text:?}");
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "no raw control character reaches the terminal: {text:?}"
        );
    }

    #[test]
    fn removed_names_and_project_names_print_escaped() {
        let mut result = projects_result();
        result.project = "App\u{1b}[31m".into();
        result.env = "d\u{1b}ev".into();
        result.gateway = "g\rw".into();
        result.removed = vec!["ignition/\u{1b}]0;title\u{7}".to_string()];
        result.removed_count = 1;
        result.warnings = vec!["w\u{1b}x".to_string()];
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("project App\\u{1b}[31m on g\\rw (env d\\u{1b}ev, release v1)"),
            "{text:?}"
        );
        assert!(
            text.contains("removed: ignition/\\u{1b}]0;title\\u{7}"),
            "{text:?}"
        );
        assert!(text.contains("warning: w\\u{1b}x"), "{text:?}");
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
    }

    #[test]
    fn parent_line_names_the_parent_or_none_and_prints_escaped() {
        let mut result = projects_result();
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("\nparent: none\n"), "{text:?}");
        result.parent = Some("WHK\u{1b}[2J-Global".to_string());
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("\nparent: WHK\\u{1b}[2J-Global\n"),
            "{text:?}"
        );
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
    }

    #[test]
    fn release_line_names_the_previous_release_or_none() {
        let mut result = projects_result();
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("release: v1 (last deployed by this tool: none)"),
            "{text:?}"
        );
        result.previous_release = Some("v0.9.0".into());
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("release: v1 (last deployed by this tool: v0.9.0)"),
            "{text:?}"
        );
    }

    #[test]
    fn record_action_says_only_the_record_is_written() {
        use ignition_core::deploy::projects::ProjectAction;
        let mut result = projects_result();
        result.action = ProjectAction::Record;
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("check: record the release only (no project change)"),
            "{text:?}"
        );
    }

    /// The restore command holds the project name and a run path from the
    /// repo: an escape byte in either reaches the terminal as text.
    #[test]
    fn unverified_verdict_lines_print_the_restore_command_escaped() {
        use ignition_core::actions::deploy_projects::ProjectOutcome;
        let mut result = projects_result();
        result.check = false;
        result.outcome = ProjectOutcome::ImportedUnverified;
        result.ok = false;
        result.slug = Some("deploy_project_unverified".into());
        result.run_id = Some("r1".into());
        result.run_dir = Some(".ign/deploy/g\u{1b}w/r1".into());
        result.restore_command = Some(
            "ign project import 'A\u{1b}[2J' --file .ign/deploy/g\u{1b}w/r1/export/x.zip --collision-policy overwrite --yes"
                .into(),
        );
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("verdict: deploy_project_unverified"),
            "{text:?}"
        );
        assert!(
            text.contains("A\\u{1b}[2J' --file .ign/deploy/g\\u{1b}w/r1/export/x.zip"),
            "{text:?}"
        );
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        // A created project saved no pre-image, so there is nothing to run.
        result.restore_command = None;
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("restore: none"), "{text:?}");
    }

    /// 26-11: a rolled-back run says so in the verdict line, prints no
    /// restore command, and lists what the rollback put back; every name is
    /// escaped.
    /// 26-13: the backup-unsynced verdict of a tag-owning run names the
    /// reason and says nothing was undone; never the unverified-import text.
    #[test]
    fn backup_unsynced_verdict_lines_name_the_reason() {
        use ignition_core::actions::deploy_projects::{ProjectOutcome, ProjectsEvent};
        use ignition_core::deploy::pair::UnsyncedReason;
        use ignition_core::deploy::tag_converge::TagsBackupReport;
        use ignition_core::deploy::tag_plan::{TagPlan, TagsReport};
        let mut result = projects_result();
        result.check = false;
        result.outcome = ProjectOutcome::AppliedBackupUnsynced;
        result.ok = false;
        result.slug = Some("deploy_backup_unsynced".into());
        result.record_written = true;
        result.run_id = Some("r1".into());
        result.run_dir = Some(".ign/deploy/gw/r1".into());
        let plan = TagPlan {
            providers: Vec::new(),
            tags_sha256: "a".repeat(64),
            live_sha256: "b".repeat(64),
            plan_sha256: "c".repeat(64),
        };
        let mut tags = TagsReport::from_plan(&plan, &std::collections::BTreeMap::new(), 200);
        tags.backup = Some(TagsBackupReport {
            converged: false,
            reason: Some(UnsyncedReason::ContentDiffers),
            budget_s: 300,
            elapsed_s: 600,
            resync_sent: true,
            providers: vec!["Plant\u{1b}A".into()],
            differing: vec!["Plant\u{1b}A".into()],
        });
        result.tags = Some(Box::new(tags));
        let text = deploy_projects_human_lines(&result).join("\n");
        for needle in [
            "outcome: applied_backup_unsynced (NOT verified)",
            "verdict: deploy_backup_unsynced: the tags and the project are applied, verified and recorded on the master, and the backup did not prove it holds the owned tags (content_differs); nothing was rolled back",
            "  backup: NOT converged (content_differs) after 600 s, one resync sent to the master; differs: Plant\\u{1b}A",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        assert!(!text.contains("does not equal the artifact"), "{text}");
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        let line = |e| describe_projects_event(&e);
        assert!(line(ProjectsEvent::BackupWaitStarted { budget_s: 300 }).contains("300 s"));
        assert!(
            line(ProjectsEvent::BackupVerdict {
                converged: false,
                reason: Some("not_syncing"),
            })
            .contains("(not_syncing)")
        );
    }

    #[test]
    fn rolled_back_verdict_lines_name_what_was_restored() {
        use ignition_core::actions::deploy_projects::{
            ProjectOutcome, ProjectsEvent, RollbackCause,
        };
        use ignition_core::deploy::tag_plan::{TagPlan, TagRollback, TagVerify, TagsReport};
        let mut result = projects_result();
        result.check = false;
        result.outcome = ProjectOutcome::RolledBack;
        result.ok = false;
        result.slug = Some("deploy_rolled_back".into());
        result.run_id = Some("r1".into());
        result.run_dir = Some(".ign/deploy/gw/r1".into());
        let plan = TagPlan {
            providers: Vec::new(),
            tags_sha256: "a".repeat(64),
            live_sha256: "b".repeat(64),
            plan_sha256: "c".repeat(64),
        };
        let mut tags = TagsReport::from_plan(&plan, &std::collections::BTreeMap::new(), 200);
        tags.rollback = Some(TagRollback {
            cause: "project_unverified".into(),
            detail: "the project read back does not equal the artifact".into(),
            reimported: vec!["[PlantA]Line1/Co\u{1b}unt".into(), "[PlantA]Line1/V".into()],
            reimported_count: 2,
            carried: vec!["[PlantA]Line1/V".into()],
            carried_count: 1,
            pruned: vec!["[PlantA]Line1/V/W\u{1b}eigh".into()],
            pruned_count: 1,
            undeletable: Vec::new(),
            undeletable_count: 0,
            groups_restored: true,
            provider_restored: vec!["Plant\u{1b}A".into()],
            provider_deleted: vec!["PlantB".into()],
            project_reimported: true,
            verify: Some(TagVerify {
                equal: true,
                settled: true,
                reads: 2,
                elapsed_s: 0.5,
                mismatches: Vec::new(),
                mismatches_count: 0,
            }),
            deleted: Vec::new(),
            deleted_count: 0,
        });
        result.tags = Some(Box::new(tags));
        let text = deploy_projects_human_lines(&result).join("\n");
        for needle in [
            "outcome: rolled_back (NOT verified)",
            "verdict: deploy_rolled_back: the run failed after its first tag write and was rolled back automatically: the tags and the project were restored and verified",
            "  rollback (project_unverified): the project read back does not equal the artifact",
            "  restored [PlantA]Line1/Co\\u{1b}unt",
            "  restored [PlantA]Line1/V (Overwrite with its live value)",
            "  pruned [PlantA]Line1/V/W\\u{1b}eigh (shape changed by the run; removed before its node's full pre-image)",
            "  tag groups put back from the run's snapshot",
            "  provider Plant\\u{1b}A: settings put back",
            "  provider PlantB: deleted (the run created it)",
            "  project imported again from its pre-image",
            "  rollback verify: equal after 2 read(s) in 0.5 s",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        assert!(!text.contains("restore:"), "no restore command: {text}");
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        result.outcome = ProjectOutcome::TagsRolledBack;
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("the tags were (the project was not imported) restored"),
            "{text}"
        );

        let line = |e| describe_projects_event(&e);
        assert!(
            line(ProjectsEvent::RollbackStarted {
                cause: RollbackCause::TagVerifyFailed
            })
            .contains("rollback started (tag_verify_failed)")
        );
        assert!(line(ProjectsEvent::RollbackVerified { equal: false }).contains("NOT green"));
        assert!(line(ProjectsEvent::ProjectRestored { equal: true }).contains("read back equal"));
        assert!(
            line(ProjectsEvent::TagProviderRestored {
                provider: "P\u{1b}".into(),
                action: "delete"
            })
            .contains("P\\u{1b} deleted")
        );
        assert!(
            line(ProjectsEvent::TagGroupsRestored {
                providers: vec!["PlantA".into()]
            })
            .contains("PlantA put back")
        );
    }

    /// 26-19: `data.tags.delete_route` is one line, and the paths the
    /// rollback removed through the route are listed; names are escaped and
    /// no secret-shaped key is ever printed.
    #[test]
    fn delete_route_and_removed_paths_lines() {
        use ignition_core::actions::deploy_projects::{ProjectOutcome, ProjectsEvent};
        use ignition_core::deploy::tag_plan::{
            TagDeleteRouteReport, TagPlan, TagRollback, TagsReport,
        };
        let report = |configured: bool, ready: bool| TagDeleteRouteReport {
            configured,
            missing: if configured {
                Vec::new()
            } else {
                vec!["webdev_tag_delete_secret".into(), "IGN\u{1b}USER".into()]
            },
            ready,
            route_version: ready.then(|| "1.3.0".to_string()),
            providers_not_allowed: if ready {
                vec!["Plant\u{1b}B".into()]
            } else {
                Vec::new()
            },
            problem: (configured && !ready).then(|| "routes_not_deployed".to_string()),
        };
        assert_eq!(
            delete_route_line(&report(false, false)),
            "  tag-delete route: not configured (missing: webdev_tag_delete_secret, IGN\\u{1b}USER)"
        );
        assert_eq!(
            delete_route_line(&report(true, false)),
            "  tag-delete route: NOT ready (routes_not_deployed); a rollback cannot remove created tags"
        );
        assert_eq!(
            delete_route_line(&report(true, true)),
            "  tag-delete route: ready (route version 1.3.0); it does not allow Plant\\u{1b}B"
        );

        let mut result = projects_result();
        result.check = false;
        result.outcome = ProjectOutcome::TagsRolledBack;
        let plan = TagPlan {
            providers: Vec::new(),
            tags_sha256: "a".repeat(64),
            live_sha256: "b".repeat(64),
            plan_sha256: "c".repeat(64),
        };
        let mut tags = TagsReport::from_plan(&plan, &std::collections::BTreeMap::new(), 200);
        tags.delete_route = Some(report(true, true));
        tags.rollback = Some(TagRollback {
            cause: "tag_step_failed".into(),
            detail: "an import failed".into(),
            reimported: Vec::new(),
            reimported_count: 0,
            carried: Vec::new(),
            carried_count: 0,
            pruned: Vec::new(),
            pruned_count: 0,
            undeletable: Vec::new(),
            undeletable_count: 0,
            groups_restored: false,
            provider_restored: Vec::new(),
            provider_deleted: Vec::new(),
            project_reimported: false,
            verify: None,
            deleted: vec!["[PlantA]Line1/Sp\u{1b}eed".into()],
            deleted_count: 1,
        });
        result.tags = Some(Box::new(tags));
        let text = deploy_projects_human_lines(&result).join("\n");
        for needle in [
            "  tag-delete route: ready (route version 1.3.0)",
            "  removed [PlantA]Line1/Sp\\u{1b}eed (created by the run, through the tag-delete route)",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );

        let line = |e| describe_projects_event(&e);
        assert_eq!(
            line(ProjectsEvent::TagDeleteSent {
                provider: "PlantA".into(),
                paths: vec!["Line1/Speed".into()],
                rollback: true
            }),
            "tag delete sent to the tag-delete route: provider PlantA, 1 path(s) the run created \
             (rollback)"
        );
        assert_eq!(
            line(ProjectsEvent::TagDeleteAnswered {
                provider: "PlantA".into(),
                clean: false,
                deleted: 0
            }),
            "tag delete in provider PlantA answered: 0 removed, NOT clean"
        );
    }

    #[test]
    fn project_progress_lines_carry_ids_and_flags_only() {
        use ignition_core::actions::deploy_projects::{ProjectOutcome, ProjectsEvent};
        use ignition_core::deploy::projects::ProjectAction;
        let line = |e| describe_projects_event(&e);
        assert_eq!(
            line(ProjectsEvent::RunStarted {
                run_id: "r\u{1b}1".into(),
                action: ProjectAction::Import
            }),
            "run r\\u{1b}1 started: import"
        );
        assert!(line(ProjectsEvent::PreImageExported { bytes: 7 }).contains("(7 bytes)"));
        assert!(line(ProjectsEvent::Verified { equal: false }).contains("NOT green"));
        assert!(line(ProjectsEvent::Verified { equal: true }).contains("green"));
        assert!(line(ProjectsEvent::HostPreImageWritten { files: 4 }).contains("(4 file(s))"));
        assert_eq!(
            line(ProjectsEvent::JournalWritten {
                state: "rolling_back"
            }),
            "host journal written: rolling_back"
        );
        assert_eq!(line(ProjectsEvent::JournalCleared), "host journal cleared");
        assert_eq!(
            line(ProjectsEvent::Finished {
                outcome: ProjectOutcome::ImportedUnverified
            }),
            "finished: imported_unverified"
        );
    }

    #[test]
    fn release_drift_prints_one_line() {
        use ignition_core::deploy::release_drift::DriftStatus;
        let mut result = projects_result();
        assert_eq!(
            release_drift_line(&result),
            "release drift: not checked (no_release_record)"
        );
        result.release_drift.reason = None;
        result.release_drift.status = DriftStatus::None;
        assert_eq!(release_drift_line(&result), "release drift: none");
        result.release_drift.reason = Some("git_managed".to_string());
        assert_eq!(
            release_drift_line(&result),
            "release drift: none (project files: git_managed)"
        );
        result.release_drift.reason = None;
        result.release_drift.status = DriftStatus::Found;
        result.release_drift.previous_release = Some("v0\u{1b}[2J".to_string());
        result.release_drift.files_count = 2;
        result.release_drift.tags_count = 1;
        assert_eq!(
            release_drift_line(&result),
            "release drift: 2 file(s), 1 tag(s) differ from v0\\u{1b}[2J and v1"
        );
        assert!(
            deploy_projects_human_lines(&result).contains(&release_drift_line(&result)),
            "the human output holds the line"
        );
    }

    #[test]
    fn first_change_reason_and_warnings_print_escaped() {
        let mut result = projects_result();
        result.allow_first_change = Some("adopt\u{1b}[2J".to_string());
        result.allow_downgrade = true;
        result.warnings = vec!["project App: the live project no longer matches".to_string()];
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("first change allowed: adopt\\u{1b}[2J"),
            "{text:?}"
        );
        assert!(text.contains("downgrade allowed"), "{text:?}");
        assert!(
            text.contains("warning: project App: the live project no longer matches"),
            "{text:?}"
        );
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
    }

    // ---- Tags the project uses (quick task 261106-bt0) ------------------------

    fn missing(path: &str, files: &[&str]) -> ignition_core::deploy::project_tags::MissingTag {
        ignition_core::deploy::project_tags::MissingTag {
            path: path.to_string(),
            files: files.iter().map(|f| (*f).to_string()).collect(),
        }
    }

    /// R1: the count, up to 20 paths with their files, the rest counted, the
    /// warning line and the limit text.
    #[test]
    fn missing_tags_human_form_lists_paths_files_a_warning_and_the_limit() {
        let mut result = projects_result();
        result.missing_tags = Some(
            (0..25)
                .map(|n| {
                    missing(
                        &format!("[default]Area/T{n:02}"),
                        &["ignition/timer/Poll/handleTimerEvent.py", "ignition/b.py"],
                    )
                })
                .collect(),
        );
        result.missing_tags_count = Some(25);
        result.warnings =
            vec!["project App: 25 tag path(s) the project uses are not on gateway gw".to_string()];
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("tags: 25 tag path(s)"), "{text}");
        assert!(
            text.contains(
                "  [default]Area/T00  used in ignition/timer/Poll/handleTimerEvent.py, ignition/b.py"
            ),
            "{text}"
        );
        assert!(text.contains("[default]Area/T19"), "{text}");
        assert!(!text.contains("[default]Area/T20"), "{text}");
        assert!(text.contains("  ... and 5 more"), "{text}");
        assert!(
            text.contains("warning: project App: 25 tag path(s)"),
            "{text}"
        );
        assert!(
            text.contains(ignition_core::deploy::project_tags::MISSING_TAGS_LIMIT),
            "{text}"
        );
        assert!(!text.contains("no missing"), "{text}");
    }

    /// R2: after a failed read the output says NOT CHECKED and never that
    /// nothing is missing.
    #[test]
    fn missing_tags_failed_read_prints_not_checked_and_never_no_missing() {
        use ignition_core::deploy::project_tags::TagsUnavailable;
        let mut result = projects_result();
        result.missing_tags = None;
        result.missing_tags_count = None;
        result.missing_tags_unknown_providers = None;
        result.missing_tags_unknown_providers_count = None;
        result.missing_tags_unavailable = Some(vec![
            TagsUnavailable {
                provider: None,
                reason: "the gateway's tag providers could not be listed (network_error)".into(),
            },
            TagsUnavailable {
                provider: Some("default".into()),
                reason: "the provider's tag export could not be read (auth_rejected)".into(),
            },
        ]);
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("tags: NOT CHECKED (every provider): the gateway's tag providers"),
            "{text}"
        );
        assert!(text.contains("tags: NOT CHECKED (default): "), "{text}");
        assert!(!text.contains("no missing"), "{text}");
        assert!(
            text.contains(ignition_core::deploy::project_tags::MISSING_TAGS_LIMIT),
            "{text}"
        );
    }

    /// R3: only a clean read of everything says nothing is missing, and an
    /// unknown provider alone suppresses that line.
    #[test]
    fn missing_tags_no_missing_line_needs_every_list_empty() {
        use ignition_core::deploy::project_tags::UnknownProvider;
        let mut result = projects_result();
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("tags: no missing tag paths found"), "{text}");
        assert!(
            text.contains(ignition_core::deploy::project_tags::MISSING_TAGS_LIMIT),
            "the limit is always printed: {text}"
        );

        result.missing_tags_unknown_providers = Some(vec![UnknownProvider {
            provider: "ghost".into(),
            path_count: 2,
            files: vec!["ignition/script-python/a/code.py".into()],
        }]);
        result.missing_tags_unknown_providers_count = Some(1);
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(!text.contains("no missing"), "{text}");
        assert!(
            text.contains("tags: 1 provider(s) the project references are not on gateway gw"),
            "{text}"
        );
        assert!(
            text.contains("  ghost: 2 path(s), used in ignition/script-python/a/code.py"),
            "{text}"
        );
    }

    /// R4: nothing taken from a repo or a gateway reaches the terminal as a
    /// control sequence.
    #[test]
    fn missing_tags_values_print_escaped() {
        use ignition_core::deploy::project_tags::{TagsUnavailable, UnknownProvider};
        let mut result = projects_result();
        result.missing_tags = Some(vec![missing(
            "[default]A/\u{1b}[2Jevil",
            &["ignition/\u{1b}]0;x\u{7}.py"],
        )]);
        result.missing_tags_count = Some(1);
        result.missing_tags_unknown_providers = Some(vec![UnknownProvider {
            provider: "gh\u{1b}ost".into(),
            path_count: 1,
            files: vec!["a\u{1b}b.py".into()],
        }]);
        result.missing_tags_unknown_providers_count = Some(1);
        result.missing_tags_unavailable = Some(vec![TagsUnavailable {
            provider: Some("pro\u{1b}v".into()),
            reason: "re\u{1b}ason".into(),
        }]);
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("[default]A/\\u{1b}[2Jevil"), "{text:?}");
        assert!(text.contains("gh\\u{1b}ost"), "{text:?}");
        assert!(text.contains("pro\\u{1b}v"), "{text:?}");
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "no raw control character reaches the terminal: {text:?}"
        );
    }

    // ---- 27-13: the gateway repository's lines ----

    fn git_node(
        state: &'static str,
    ) -> ignition_core::actions::deploy_projects::git::NodeGitReport {
        ignition_core::actions::deploy_projects::git::NodeGitReport {
            node: "nodes.master".into(),
            state,
            reason: None,
            branch: Some("production".into()),
            branch_source: Some("config"),
            remote: Some("capapp".into()),
            remote_url: Some("https://git.example.invalid/capapp.git".into()),
            head: Some("0123456789abcdef0123456789abcdef01234567".into()),
            adopted: false,
            unpushed: Vec::new(),
            not_merged: Vec::new(),
            not_merged_count: 0,
            dirty: Some(Vec::new()),
            dirty_count: Some(0),
            dirty_source: Some("release_store"),
            hazards: Vec::new(),
            save: None,
            restore: None,
            pending_removal: None,
        }
    }

    fn git_report(
        node: ignition_core::actions::deploy_projects::git::NodeGitReport,
    ) -> Box<ignition_core::actions::deploy_projects::git::GitReport> {
        Box::new(ignition_core::actions::deploy_projects::git::GitReport {
            release_commit: "fedcba9876543210fedcba9876543210fedcba98".into(),
            nodes: vec![node],
            expected_drift: None,
            expected_drift_count: None,
            expected_drift_complete: false,
            would_discard: None,
            discarded: None,
            hazards_acknowledged: None,
        })
    }

    fn restore_info() -> ignition_core::actions::deploy_projects::git::RestoreInfo {
        ignition_core::actions::deploy_projects::git::RestoreInfo {
            restored: true,
            advanced: true,
            verified: true,
            post_status: Some("matched"),
            post_status_note: None,
            dropped: Vec::new(),
            dropped_count: 0,
            reason: None,
            save_kept: false,
        }
    }

    #[test]
    fn git_lines_for_a_managed_check_say_drift_is_unknown() {
        let mut result = projects_result();
        result.git = Some(git_report(git_node("managed")));
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("git master: managed on production at 0123456789ab"),
            "{text}"
        );
        assert!(text.contains("unpushed 0, not merged 0, dirty 0"), "{text}");
        assert!(
            text.contains("expected drift: unknown until the import"),
            "{text}"
        );
        assert!(!text.contains("restore:"), "no restore in a check: {text}");
        assert!(!text.contains("https://"), "no URL in the lines: {text}");
        let mut none = projects_result();
        none.git = None;
        assert!(
            !deploy_projects_human_lines(&none)
                .join("\n")
                .contains("git master")
        );
    }

    #[test]
    fn git_lines_name_an_adopted_node_and_its_branch_source() {
        let mut node = git_node("adoptable");
        node.adopted = true;
        node.branch_source = Some("git_yaml");
        let mut result = projects_result();
        result.git = Some(git_report(node));
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("adopted onto production (branch from git.yaml)"),
            "{text}"
        );
        let mut node = git_node("adoptable");
        node.adopted = true;
        node.branch_source = Some("target");
        result.git = Some(git_report(node));
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("(branch from target)"), "{text}");
    }

    #[test]
    fn git_lines_list_hazards_gate_counts_and_gateway_object_dirty_paths() {
        let mut node = git_node("managed");
        node.hazards = vec!["tags_restore".into(), "images_restore".into()];
        node.unpushed = vec!["a".repeat(40)];
        node.not_merged = vec!["b".repeat(40), "c".repeat(40)];
        node.not_merged_count = 2;
        node.dirty = Some(vec!["ignition/script-python/a\u{1b}[2J.py".into()]);
        node.dirty_count = Some(1);
        node.dirty_source = Some("gateway_objects");
        let mut result = projects_result();
        result.git = Some(git_report(node));
        let text = deploy_projects_human_lines(&result).join("\n");
        for needle in [
            "hazards: tags_restore, images_restore",
            "unpushed 1, not merged 2, dirty 1 (dirty from the gateway's own objects)",
            "  unpushed: aaaaaaaaaaaa",
            "  not merged: bbbbbbbbbbbb, cccccccccccc",
            "  dirty: ignition/script-python/a\\u{1b}[2J.py",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
    }

    #[test]
    fn git_lines_show_the_hazard_acknowledgement_escaped() {
        let mut node = git_node("managed");
        node.hazards = vec!["import_tags".into()];
        let mut git = git_report(node);
        git.hazards_acknowledged = Some("tags on purpose\u{1b}[2J".to_string());
        let mut result = projects_result();
        result.git = Some(git);
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("hazards: import_tags"), "{text}");
        assert!(
            text.contains("git sync hazards acknowledged: tags on purpose\\u{1b}[2J"),
            "{text}"
        );
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
    }

    #[test]
    fn git_lines_for_a_green_run_show_the_restore_and_the_drift() {
        use ignition_core::actions::deploy_projects::git::SaveInfo;
        let mut node = git_node("managed");
        node.save = Some(SaveInfo {
            path: "ign-deploy/gw/projects/App/git-save/r1/repo".into(),
            files: 12,
            bytes: 3400,
        });
        let mut restore = restore_info();
        restore.dropped = vec!["ignition/script-python/x.py".into()];
        restore.dropped_count = 1;
        node.restore = Some(restore);
        let mut report = git_report(node);
        report.expected_drift = Some(vec!["a".into(), "b".into()]);
        report.expected_drift_count = Some(2);
        report.expected_drift_complete = true;
        let mut result = projects_result();
        result.check = false;
        result.outcome = ignition_core::actions::deploy_projects::ProjectOutcome::Imported;
        result.run_id = Some("r1".into());
        result.run_dir = Some(".ign/deploy/gw/r1".into());
        result.git = Some(report);
        let text = deploy_projects_human_lines(&result).join("\n");
        for needle in [
            "restore: .git put back, advanced to the release, read back",
            "post status: matched",
            "dropped by the gateway: 1",
            "save removed",
            "expected drift: 2 (after import)",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }

        // An ssh node's disk status is not run.
        let mut ssh = restore_info();
        ssh.post_status = Some("not_checked");
        let mut node = git_node("managed");
        node.restore = Some(ssh);
        result.git = Some(git_report(node));
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("post status: not checked (D-25)"), "{text}");

        // Unchanged: restored without an advance.
        let mut unchanged = restore_info();
        unchanged.advanced = false;
        let mut node = git_node("managed");
        node.restore = Some(unchanged);
        result.git = Some(git_report(node));
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("restore: restored unchanged"), "{text}");
    }

    fn would_discard() -> ignition_core::actions::deploy_projects::git::WouldDiscard {
        use ignition_core::actions::deploy_projects::git::{DiscardDirty, WouldDiscard};
        WouldDiscard {
            dirty: DiscardDirty::Listed,
            paths: vec![
                "ignition/script-python/a\u{1b}[2J.py".into(),
                "project.json".into(),
            ],
            paths_count: 2,
            commits: vec!["a".repeat(40)],
            evidence: "export/CapApp.zip".into(),
        }
    }

    #[test]
    fn would_discard_line_lists_paths_commits_and_evidence_in_a_check() {
        let mut report = git_report(git_node("managed"));
        report.would_discard = Some(would_discard());
        let mut result = projects_result();
        result.git = Some(report);
        let text = deploy_projects_human_lines(&result).join("\n");
        for needle in [
            "would discard: 2 dirty path(s); commits aaaaaaaaaaaa;",
            "export/CapApp.zip in the run directory",
            "  dirty: ignition/script-python/a\\u{1b}[2J.py, project.json",
            "refs/ign-discarded/<run-id>",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        assert!(
            !text.contains("discarded:"),
            "a check has not discarded: {text}"
        );
        assert!(!text.contains("reason:"), "{text}");
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );

        // Nothing to discard, no override: no lines at all.
        result.git = Some(git_report(git_node("managed")));
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            !text.contains("would discard") && !text.contains("discarded:"),
            "{text}"
        );
    }

    #[test]
    fn discarded_line_names_the_evidence_the_ref_and_escapes_the_reason() {
        use ignition_core::actions::deploy_projects::git::{DiscardDirty, DiscardedReport};
        let mut report = git_report(git_node("managed"));
        report.discarded = Some(DiscardedReport {
            reason: "drop it\u{1b}[31m\nsecond $(id)".into(),
            dirty: DiscardDirty::Listed,
            paths: vec!["project.json".into()],
            paths_count: 1,
            commits: vec!["b".repeat(40)],
            keep_ref: Some("refs/ign-discarded/20261114T101500Z-ab12".into()),
            evidence: "export/CapApp.zip".into(),
        });
        let mut result = projects_result();
        result.check = false;
        result.run_id = Some("20261114T101500Z-ab12".into());
        result.run_dir = Some(".ign/deploy/gw/20261114T101500Z-ab12".into());
        result.git = Some(report);
        let text = deploy_projects_human_lines(&result).join("\n");
        for needle in [
            "discarded: 1 dirty path(s); commits bbbbbbbbbbbb;",
            ".ign/deploy/gw/20261114T101500Z-ab12/export/CapApp.zip",
            "  dirty: project.json",
            "kept: refs/ign-discarded/20261114T101500Z-ab12",
            "  reason: drop it\\u{1b}[31m\\nsecond $(id)",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        assert!(!text.contains("would discard"), "{text}");
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "no raw control character reaches the terminal: {text:?}"
        );

        // A discard with no abandoned commit has no keep-alive ref.
        if let Some(d) = report_discarded_mut(&mut result) {
            d.commits.clear();
            d.keep_ref = None;
        }
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(text.contains("no commits;"), "{text}");
        assert!(text.contains("kept: no keep-alive ref"), "{text}");
    }

    fn report_discarded_mut(
        result: &mut ignition_core::actions::deploy_projects::DeployProjectsResult,
    ) -> Option<&mut ignition_core::actions::deploy_projects::git::DiscardedReport> {
        result.git.as_mut()?.discarded.as_mut()
    }

    /// D-24: dirty paths read from the gateway's own objects (an unpushed
    /// HEAD) are listed, and the line says where they came from.
    #[test]
    fn would_discard_line_says_when_the_dirty_paths_came_from_gateway_objects() {
        let mut node = git_node("managed");
        node.dirty_source = Some("gateway_objects");
        node.unpushed = vec!["a".repeat(40)];
        let mut report = git_report(node);
        report.would_discard = Some(would_discard());
        let mut result = projects_result();
        result.git = Some(report);
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains(
                "would discard: 2 dirty path(s) (read from the gateway's own git objects; the commit is not on the remote);"
            ),
            "{text}"
        );
        assert!(
            text.contains("  dirty: "),
            "the paths are still listed: {text}"
        );
        assert!(!text.contains("dirty: unknown"), "{text}");
    }

    #[test]
    fn git_restore_failed_outcome_names_the_reason_and_the_copy() {
        use ignition_core::actions::deploy_projects::ProjectOutcome;
        use ignition_core::actions::deploy_projects::git::SaveInfo;
        let mut node = git_node("managed");
        node.save = Some(SaveInfo {
            path: "ign-deploy/gw/projects/App/git-save/r1/repo".into(),
            files: 12,
            bytes: 3400,
        });
        let mut restore = restore_info();
        restore.restored = false;
        restore.advanced = false;
        restore.verified = false;
        restore.post_status = None;
        restore.reason = Some("designer_attached".into());
        restore.save_kept = true;
        node.restore = Some(restore);
        let mut result = projects_result();
        result.check = false;
        result.outcome = ProjectOutcome::GitRestoreFailed;
        result.ok = false;
        result.slug = Some("deploy_git_restore_failed".into());
        result.record_written = true;
        result.run_id = Some("r1".into());
        result.run_dir = Some(".ign/deploy/gw/r1".into());
        result.git = Some(git_report(node));
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains(
                "outcome: git_restore_failed (project deployed, .git not handed over on \
                 nodes.master: designer_attached; copy at \
                 ign-deploy/gw/projects/App/git-save/r1/repo)"
            ),
            "{text}"
        );
        assert!(
            !text.contains("NOT verified"),
            "the deploy is verified: {text}"
        );
        assert!(
            !text.contains("does not equal the artifact"),
            "not the unverified-import verdict: {text}"
        );
        assert!(
            text.contains("verdict: deploy_git_restore_failed"),
            "{text}"
        );
        assert!(
            text.contains("restore: failed (designer_attached); the repository was not advanced"),
            "{text}"
        );
        assert!(text.contains("save kept"), "{text}");
    }

    /// A pair result: the master handed over green, the backup did not.
    fn failed_pair_result(
        backup_reason: &str,
    ) -> ignition_core::actions::deploy_projects::DeployProjectsResult {
        use ignition_core::actions::deploy_projects::ProjectOutcome;
        use ignition_core::actions::deploy_projects::git::SaveInfo;
        let mut master = git_node("managed");
        master.save = Some(SaveInfo {
            path: "ign-deploy/gw/projects/App/git-save/r1/repo".into(),
            files: 12,
            bytes: 3400,
        });
        // The master's save was removed after a green restore.
        master.restore = Some(restore_info());
        let mut backup = git_node("managed");
        backup.node = "nodes.backup".into();
        backup.save = Some(SaveInfo {
            path: "ign-deploy/gw/projects/App/git-save/r1/backup-repo".into(),
            files: 9,
            bytes: 2100,
        });
        let mut restore = restore_info();
        restore.restored = false;
        restore.advanced = false;
        restore.verified = false;
        restore.post_status = None;
        restore.reason = Some(backup_reason.into());
        restore.save_kept = true;
        backup.restore = Some(restore);
        let mut report = git_report(master);
        report.nodes.push(backup);
        let mut result = projects_result();
        result.check = false;
        result.outcome = ProjectOutcome::GitRestoreFailed;
        result.ok = false;
        result.slug = Some("deploy_git_restore_failed".into());
        result.record_written = true;
        result.run_id = Some("r1".into());
        result.run_dir = Some(".ign/deploy/gw/r1".into());
        result.git = Some(report);
        result
    }

    #[test]
    fn git_restore_failed_line_names_the_failed_backup() {
        let result = failed_pair_result("backup_unsynced");
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains(
                "outcome: git_restore_failed (project deployed, .git not handed over on \
                 nodes.backup: backup_unsynced; copy at \
                 ign-deploy/gw/projects/App/git-save/r1/backup-repo)"
            ),
            "{text}"
        );
        let outcome = text
            .lines()
            .find(|l| l.starts_with("outcome:"))
            .expect("an outcome line");
        assert!(!outcome.contains("unknown"), "{outcome}");
        assert!(!outcome.contains("nothing was changed"), "{outcome}");
        assert!(
            !text.contains("named above"),
            "the verdict points at the printed copy: {text}"
        );
        assert!(text.contains("copy named in the outcome line"), "{text}");
    }

    /// 27-37: the backup's `project.json` is gone after the deploy. The
    /// verdict says what is at risk and what to do, and never sends the
    /// operator to restore `.git` from the copy.
    #[test]
    fn git_verdict_for_backup_project_json_missing() {
        let mut result = failed_pair_result("backup_project_json_missing");
        // The repository was advanced; only the manifest file is the finding.
        let backup = result.git.as_mut().expect("git").nodes[1]
            .restore
            .as_mut()
            .expect("restore");
        backup.restored = true;
        backup.advanced = true;
        backup.verified = true;
        let text = deploy_projects_human_lines(&result).join("\n");
        let verdict = text
            .lines()
            .find(|l| l.starts_with("verdict:"))
            .expect("a verdict line");
        for needle in [
            "verdict: deploy_git_restore_failed",
            "the project was deployed, read back equal and recorded on the master",
            "the backup's project.json is missing",
            "the backup will lose the project on its next restart",
            "ign does not repair this",
            "put project.json back on the backup before it restarts",
        ] {
            assert!(verdict.contains(needle), "{needle:?} is missing: {verdict}");
        }
        assert!(
            !verdict.contains("restore the .git") && !verdict.contains("copy named"),
            "no .git restore instruction: {verdict}"
        );
        let outcome = text
            .lines()
            .find(|l| l.starts_with("outcome:"))
            .expect("an outcome line");
        assert!(
            outcome.contains("nodes.backup: backup_project_json_missing"),
            "{outcome}"
        );
        assert!(!outcome.contains(".git not handed over"), "{outcome}");
        // Another reason keeps the 27-36 verdict.
        let other = deploy_projects_human_lines(&failed_pair_result("backup_unsynced")).join("\n");
        assert!(other.contains("restore the .git by hand"), "{other}");
    }

    /// 27-45 (F4): a ref, HEAD, config or index changed while the run wrote
    /// it. The repository is the other writer's, with the writes before it in
    /// place, so the verdict never sends the operator to put the saved copy
    /// over it; it says what happened and to check the repository first. The
    /// restore line does not say "not advanced".
    #[test]
    fn git_verdict_for_git_changed() {
        let mut result = failed_pair_result("git_changed");
        // The save was restored and the index written before the change.
        let backup = result.git.as_mut().expect("git").nodes[1]
            .restore
            .as_mut()
            .expect("restore");
        backup.restored = true;
        let text = deploy_projects_human_lines(&result).join("\n");
        let verdict = text
            .lines()
            .find(|l| l.starts_with("verdict:"))
            .expect("a verdict line");
        for needle in [
            "verdict: deploy_git_restore_failed",
            "the project was deployed, read back equal and recorded",
            "changed while ign was writing it (git_changed)",
            "the writes before it, the index first, are in place",
            "check the repository's state on the gateway",
            "do not put the saved copy over it without checking",
            "then deploy again",
        ] {
            assert!(verdict.contains(needle), "{needle:?} is missing: {verdict}");
        }
        assert!(
            !verdict.contains("restore the .git by hand"),
            "no restore-from-copy instruction: {verdict}"
        );
        let outcome = text
            .lines()
            .find(|l| l.starts_with("outcome:"))
            .expect("an outcome line");
        assert!(outcome.contains("nodes.backup: git_changed"), "{outcome}");
        assert!(
            text.contains(
                "restore: failed (git_changed); the repository was partly advanced (the writes \
                 before the changed file are in place)"
            ),
            "{text}"
        );
        assert!(
            !text.contains("restore: failed (git_changed); the repository was not advanced"),
            "{text}"
        );
        // Another reason keeps the 27-36 verdict and its restore instruction.
        let other = deploy_projects_human_lines(&failed_pair_result("backup_unsynced")).join("\n");
        assert!(other.contains("restore the .git by hand"), "{other}");
        assert!(
            !other.contains("changed while ign was writing it"),
            "{other}"
        );
    }

    /// 27-54: a pending save the journal names is gone (`git_save_missing`).
    /// The verdict says so, that the repository was not put back and that the
    /// journal was kept; it never sends the operator to restore a copy that
    /// does not exist (the lesson of CodeRabbit #57, P7).
    #[test]
    fn rollback_verdict_names_a_missing_save() {
        let mut result = failed_pair_result("git_save_missing");
        let git = result.git.as_mut().expect("git");
        git.nodes.truncate(1);
        let mut failed = restore_info();
        failed.restored = false;
        failed.advanced = false;
        failed.verified = false;
        failed.post_status = None;
        failed.reason = Some("git_save_missing".into());
        failed.save_kept = false;
        git.nodes[0].restore = Some(failed);
        let text = deploy_projects_human_lines(&result).join("\n");
        let verdict = text
            .lines()
            .find(|l| l.starts_with("verdict:"))
            .expect("a verdict line");
        for needle in [
            "the saved .git the journal names is gone",
            "git_save_missing",
            "the repository was not put back",
            "the journal was kept",
        ] {
            assert!(verdict.contains(needle), "{needle:?} is missing: {verdict}");
        }
        assert!(
            !verdict.contains("restore the .git by hand") && !verdict.contains("copy named"),
            "no copy to restore from: {verdict}"
        );
        assert!(
            !text.contains("save kept") && !text.contains("save removed"),
            "the save is neither kept nor removed: {text}"
        );
        assert!(
            text.contains(
                "restore: failed (git_save_missing); the saved .git the journal names is \
                 gone, so the repository was not put back"
            ),
            "{text}"
        );
        let outcome = text
            .lines()
            .find(|l| l.starts_with("outcome:"))
            .expect("an outcome line");
        assert!(
            outcome.contains("git_save_missing") && !outcome.contains("copy at"),
            "{outcome}"
        );
    }

    /// CodeRabbit #61: a node whose save is missing (`git_save_missing`) does
    /// not show the journal's path, files and bytes as an available save; the
    /// line says the copy the journal names could not be found or read. An
    /// available save keeps its line.
    #[test]
    fn missing_save_is_not_shown_as_an_available_save() {
        let mut result = failed_pair_result("git_save_missing");
        let git = result.git.as_mut().expect("git");
        git.nodes[1].restore.as_mut().expect("restore").save_kept = false;
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            !text.contains(
                "saved .git: ign-deploy/gw/projects/App/git-save/r1/backup-repo (9 file(s), \
                 2100 byte(s))"
            ),
            "the missing save is not shown as available: {text}"
        );
        assert!(
            text.contains(
                "saved .git (as the journal names it; it could not be found or read): \
                 ign-deploy/gw/projects/App/git-save/r1/backup-repo"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "saved .git: ign-deploy/gw/projects/App/git-save/r1/repo (12 file(s), 3400 \
                 byte(s))"
            ),
            "an available save keeps its line: {text}"
        );
    }

    /// CodeRabbit #57: a `.git` that could not be saved was never touched and
    /// no copy exists, so the verdict never sends the operator to one.
    #[test]
    fn git_verdict_without_a_kept_save_names_no_copy() {
        let mut result = failed_pair_result("restore_failed");
        let git = result.git.as_mut().expect("git");
        git.nodes.truncate(1);
        let mut failed = restore_info();
        failed.restored = false;
        failed.advanced = false;
        failed.verified = false;
        failed.post_status = None;
        failed.reason = Some("restore_failed".into());
        failed.save_kept = false;
        git.nodes[0].save = None;
        git.nodes[0].restore = Some(failed);
        let text = deploy_projects_human_lines(&result).join("\n");
        let verdict = text
            .lines()
            .find(|l| l.starts_with("verdict:"))
            .expect("a verdict line");
        assert!(
            !verdict.contains("restore the .git") && !verdict.contains("copy named"),
            "no copy to restore from: {verdict}"
        );
        assert!(verdict.contains("nothing was changed in .git"), "{verdict}");
        assert!(
            verdict.contains("reason named in the outcome line"),
            "{verdict}"
        );
    }

    #[test]
    fn git_restore_failed_line_master_failure_unchanged_shape() {
        use ignition_core::actions::deploy_projects::git::SaveInfo;
        let mut result = failed_pair_result("designer_attached");
        let git = result.git.as_mut().expect("git");
        // The master fails; the backup is green.
        git.nodes[0].save = Some(SaveInfo {
            path: "ign-deploy/gw/projects/App/git-save/r1/repo".into(),
            files: 12,
            bytes: 3400,
        });
        let mut failed = restore_info();
        failed.restored = false;
        failed.advanced = false;
        failed.reason = Some("designer_attached".into());
        failed.save_kept = true;
        git.nodes[0].restore = Some(failed);
        git.nodes[1].restore = Some(restore_info());
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains(
                "outcome: git_restore_failed (project deployed, .git not handed over on \
                 nodes.master: designer_attached; copy at \
                 ign-deploy/gw/projects/App/git-save/r1/repo)"
            ),
            "{text}"
        );
    }

    #[test]
    fn git_restore_failed_line_escapes_the_node_and_the_reason() {
        let mut result = failed_pair_result("backup_unsynced\u{1b}[2J");
        result.git.as_mut().expect("git").nodes[1].node = "nodes.b\u{7}".into();
        let text = deploy_projects_human_lines(&result).join("\n");
        let outcome = text
            .lines()
            .find(|l| l.starts_with("outcome:"))
            .expect("an outcome line");
        assert!(
            !outcome.chars().any(|c| c.is_control()),
            "no raw control character: {outcome:?}"
        );
        assert!(outcome.contains("\\u{1b}[2J"), "{outcome}");
    }

    #[test]
    fn git_lines_unadvanced_kept_repo_is_not_called_advanced() {
        // K11 and a rollback that found the repository in place and equal:
        // nothing was put back and nothing was advanced.
        let mut node = git_node("managed");
        let mut restore = restore_info();
        restore.restored = false;
        restore.advanced = false;
        restore.verified = false;
        restore.post_status = None;
        node.restore = Some(restore);
        let mut result = projects_result();
        result.check = false;
        result.outcome = ignition_core::actions::deploy_projects::ProjectOutcome::Imported;
        result.run_id = Some("r1".into());
        result.run_dir = Some(".ign/deploy/gw/r1".into());
        result.git = Some(git_report(node));
        let text = deploy_projects_human_lines(&result).join("\n");
        assert!(
            text.contains("restore: .git left in place (not advanced)"),
            "{text}"
        );
        assert!(!text.contains("advanced to the release"), "{text}");
    }

    #[test]
    fn git_events_describe_names_ids_and_the_copy_only() {
        use ignition_core::actions::deploy_projects::ProjectsEvent;
        let line = |e| describe_projects_event(&e);
        assert!(
            line(ProjectsEvent::GitStateRead {
                node: "nodes.master".into(),
                state: "managed",
                branch: Some("production".into()),
                head: Some("0123456789abcdef0123456789abcdef01234567".into()),
                unpushed: 0,
                not_merged: 0,
                dirty: Some(0),
            })
            .contains("git master: managed on production at 0123456789ab")
        );
        let failed = line(ProjectsEvent::GitRestoreFailed {
            node: "nodes.master".into(),
            reason: "designer_attached".into(),
            path: Some("ign-deploy/gw/projects/App/git-save/r1/repo".into()),
        });
        assert!(failed.contains("designer_attached") && failed.contains("git-save/r1"));
        assert!(
            line(ProjectsEvent::GitRestoreFailed {
                node: "nodes.master".into(),
                reason: "restore_failed".into(),
                path: None,
            })
            .contains("not handed over")
        );
    }
}
