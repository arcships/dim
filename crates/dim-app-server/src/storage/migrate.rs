use super::{
    arrays,
    compact::{EventColumns, decode_hex32, encode_event_id},
    identities, members, reclaim,
    sqlite::{
        DERIVED_INDEXES, FORMAT, FORMAT_BEFORE_CONTENT_COMPRESSION, LEGACY_V61_FORMAT, SCHEMA,
        UpgradeStage, WAL_LIMIT_BYTES, error, functions, grew, known_format, markers, schema,
        single_marker, startup_note_path, store_bytes, try_lock_database,
        upgrade_additive_format_in_place, upgrade_legacy_to_v61, violations, wal_path,
        write_startup_progress,
    },
    text,
    timeline::{Row, insert_timeline_event_row, output_row, read_sequence, sql_sequence},
};
use dim_agent_runtime::{AgentError, ExternalProgress, Result};
use rusqlite::{
    Connection, InterruptHandle, OpenFlags, params, params_from_iter, types::Value as SqlValue,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(400);
const PROGRESS_REPORT_OPS: i32 = 10_000;
const LEASE_MINIMUM_BYTES_PER_SECOND: u64 = 4 * 1024 * 1024;
const LEASE_MINIMUM_BUDGET: Duration = Duration::from_secs(30);

fn lease_budget(bytes: u64) -> Duration {
    Duration::from_secs(bytes / LEASE_MINIMUM_BYTES_PER_SECOND).max(LEASE_MINIMUM_BUDGET)
}

#[derive(Clone, Default)]
pub(crate) struct MigrationCancel {
    cancelled: Arc<AtomicBool>,
    interrupts: Arc<Mutex<Vec<InterruptHandle>>>,
}

impl MigrationCancel {
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let handles = std::mem::take(&mut *self.interrupts.lock().unwrap());
        if !handles.is_empty() {
            let _ = std::thread::Builder::new()
                .name("dim-sqlite-interrupt".into())
                .spawn(move || {
                    for interrupt in handles.into_iter().rev() {
                        interrupt.interrupt();
                    }
                });
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn checkpoint(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(error("the migration was cancelled"));
        }
        Ok(())
    }

    fn register(&self, connection: &Connection) {
        let handle = connection.get_interrupt_handle();
        let mut interrupts = self.interrupts.lock().unwrap();
        if self.is_cancelled() {
            drop(interrupts);
            handle.interrupt();
            return;
        }
        interrupts.push(handle);
    }
}

#[derive(Clone)]
pub(crate) struct MigrationProgress {
    external: Option<ExternalProgress>,
    cancel: MigrationCancel,
    cutover_pending: Arc<AtomicBool>,
}

pub(crate) struct LeaseGuard<'a> {
    progress: &'a MigrationProgress,
}

impl MigrationProgress {
    pub(crate) fn new(progress: Option<ExternalProgress>) -> Self {
        Self::with_cancel(progress, MigrationCancel::default())
    }

    pub(crate) fn with_cancel(progress: Option<ExternalProgress>, cancel: MigrationCancel) -> Self {
        Self {
            external: progress,
            cancel,
            cutover_pending: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn cancel(&self) -> &MigrationCancel {
        &self.cancel
    }

    pub(crate) fn is_cutover_pending(&self) -> bool {
        self.cutover_pending.load(Ordering::SeqCst)
    }

    fn set_cutover_pending(&self, pending: bool) {
        self.cutover_pending.store(pending, Ordering::SeqCst);
    }

    pub(crate) fn report(&self) {
        if let Some(external) = &self.external {
            external.report();
        }
    }

    pub(crate) fn watch(&self, connection: &mut Connection) -> Result<()> {
        self.cancel.checkpoint()?;
        self.cancel.register(connection);
        let external = self.external.clone();
        let cancel = self.cancel.clone();
        connection
            .progress_handler(
                PROGRESS_REPORT_OPS,
                Some(move || {
                    if cancel.is_cancelled() {
                        return true;
                    }
                    if let Some(external) = &external {
                        external.report();
                    }
                    false
                }),
            )
            .map_err(error)?;
        self.cancel.checkpoint()?;
        Ok(())
    }

    pub(crate) fn unwatch(&self, connection: &mut Connection) -> Result<()> {
        connection
            .progress_handler(0, None::<fn() -> bool>)
            .map_err(error)?;
        Ok(())
    }

    pub(crate) fn lease(&self, bytes: u64) -> LeaseGuard<'_> {
        if let Some(external) = &self.external {
            external.lease(lease_budget(bytes));
        }
        LeaseGuard { progress: self }
    }

    pub(crate) fn interrupted(&self, failure: AgentError) -> AgentError {
        if self.cancel.is_cancelled() {
            error("the migration was cancelled")
        } else {
            failure
        }
    }
}

impl Drop for LeaseGuard<'_> {
    fn drop(&mut self) {
        if let Some(external) = &self.progress.external {
            external.release();
        }
    }
}

pub(super) struct MigrationHeartbeat {
    stop: Arc<AtomicBool>,
    stage: Arc<Mutex<UpgradeStage>>,
    thread: Option<JoinHandle<()>>,
}

impl MigrationHeartbeat {
    fn start(path: &Path, from: u32) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stage = Arc::new(Mutex::new(UpgradeStage::Images));
        let path = path.to_path_buf();
        let thread = {
            let stop = stop.clone();
            let stage = stage.clone();
            std::thread::spawn(move || {
                let mut counter = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    counter += 1;
                    let current = *stage.lock().unwrap_or_else(|error| error.into_inner());
                    write_startup_progress(&path, from, FORMAT, counter, current);
                    std::thread::sleep(HEARTBEAT_INTERVAL);
                }
            })
        };
        Self {
            stop,
            stage,
            thread: Some(thread),
        }
    }

    fn enter(&self, stage: UpgradeStage) {
        *self.stage.lock().unwrap_or_else(|error| error.into_inner()) = stage;
    }
}

impl Drop for MigrationHeartbeat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigratedStore {
    pub from: u32,
    pub to: u32,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Default, Clone, Copy)]
pub enum OfflineMigration {
    #[default]
    Allow,
    RequireConfirmation,
    ConfirmedFrom(u32),
}

const TRANSFORMED_TABLES: &[&str] = &[
    "agent_store_format",
    "timeline_events",
    "timeline_snapshots",
    "timeline_content",
    "timeline_array_elements",
    "timeline_output_ids",
    "timeline_text",
    "timeline_text_fts",
    "timeline_text_tails",
    "timeline_text_watermarks",
];

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn shm_path(path: &Path) -> PathBuf {
    sibling_with_suffix(path, "-shm")
}

pub(super) fn commit_path(path: &Path) -> PathBuf {
    sibling_with_suffix(path, ".migrate-commit")
}

pub(super) fn has_pending_cutover(path: &Path) -> bool {
    commit_path(path).is_file()
}

fn remove_sqlite_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(wal_path(path));
    let _ = std::fs::remove_file(shm_path(path));
}

fn remove_sidecars(path: &Path, progress: &MigrationProgress) -> Result<()> {
    for sidecar in [wal_path(path), shm_path(path)] {
        if let Err(failure) = std::fs::remove_file(&sidecar)
            && failure.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error(failure));
        }
    }
    sync_parent_dir(path, progress)
}

fn file_sha256(path: &Path, progress: &MigrationProgress) -> Result<String> {
    let mut file = File::open(path).map_err(error)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        progress.cancel().checkpoint()?;
        let count = file.read(&mut buffer).map_err(error)?;
        if count == 0 {
            break;
        }
        progress.report();
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingCutover {
    from: u32,
    to: u32,
    before_bytes: u64,
    backup: PathBuf,
    staging_sha256: String,
}

fn write_pending_cutover(
    path: &Path,
    cutover: &PendingCutover,
    progress: &MigrationProgress,
    active_cutover: &mut Option<PendingCutover>,
) -> Result<()> {
    progress.cancel().checkpoint()?;
    let target = commit_path(path);
    let temp = sibling_with_suffix(path, ".migrate-commit.tmp");
    let encoded = serde_json::to_vec(cutover).map_err(error)?;
    let write_outcome = (|| -> Result<()> {
        let mut file = File::create(&temp).map_err(error)?;
        file.write_all(&encoded).map_err(error)?;
        {
            let _lease = progress.lease(0);
            file.sync_all().map_err(error)?;
        }
        Ok(())
    })();
    if let Err(failure) = write_outcome {
        let _ = std::fs::remove_file(&temp);
        return Err(failure);
    }
    if let Err(failure) = progress.cancel().checkpoint() {
        let _ = std::fs::remove_file(&temp);
        return Err(failure);
    }
    #[cfg(windows)]
    let _ = std::fs::remove_file(&target);
    if let Err(failure) = std::fs::rename(&temp, &target).map_err(error) {
        let _ = std::fs::remove_file(&temp);
        return Err(failure);
    }
    *active_cutover = Some(cutover.clone());
    progress.set_cutover_pending(true);
    sync_parent_dir(&target, progress)
}

fn read_pending_cutover(path: &Path) -> Result<Option<PendingCutover>> {
    let target = commit_path(path);
    if !target.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(&target).map_err(error)?;
    let parsed: PendingCutover = serde_json::from_slice(&bytes).map_err(|failure| {
        error(format!(
            "corrupted migration cutover journal at {}: {failure}",
            target.display()
        ))
    })?;
    Ok(Some(parsed))
}

fn resolve_database_path(path: PathBuf) -> Result<PathBuf> {
    if path.exists() {
        return path.canonicalize().map_err(error);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(error(format!("No dimcode database at {}", path.display())));
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| error(format!("No dimcode database at {}", path.display())))?;
    Ok(parent.canonicalize().map_err(error)?.join(file_name))
}

fn verify_installed_database(
    path: &Path,
    version: u32,
    fault: Option<fn(&str) -> Result<()>>,
    progress: &MigrationProgress,
) -> Result<()> {
    let mut check = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(error)?;
    progress.watch(&mut check)?;
    check.busy_timeout(Duration::from_secs(5)).map_err(error)?;
    functions(&check)?;
    let bytes = store_bytes(path);
    let schema_ok;
    let quick: String;
    {
        let _lease = progress.lease(bytes);
        check.execute_batch("BEGIN").map_err(error)?;
        schema_ok = known_format(&schema(&check)?, Some(i64::from(version))) == Some(version)
            && markers(&check)? == [i64::from(version)];
        migration_fault_point(fault, "before_quick_check")?;
        quick = check
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
            .map_err(error)?;
        let _ = check.execute_batch("COMMIT");
    }
    check.close().map_err(|(_, failure)| error(failure))?;
    if !schema_ok || quick != "ok" {
        return Err(error(format!(
            "installed v{version} database at {} failed verification ({quick})",
            path.display()
        )));
    }
    Ok(())
}

fn replace_in_two_steps(
    staging: &Path,
    path: &Path,
    old_path: &Path,
    fault: Option<fn(&str) -> Result<()>>,
    progress: &MigrationProgress,
) -> Result<()> {
    if path.is_file() {
        let _ = std::fs::remove_file(old_path);
        std::fs::rename(path, old_path).map_err(error)?;
        sync_parent_dir(path, progress)?;
    }
    migration_fault_point(fault, "between_renames")?;
    progress.cancel().checkpoint()?;
    std::fs::rename(staging, path).map_err(error)?;
    sync_parent_dir(path, progress)?;
    let _ = std::fs::remove_file(old_path);
    sync_parent_dir(path, progress)?;
    Ok(())
}

fn finish_cutover(
    path: &Path,
    cutover: &PendingCutover,
    fault: Option<fn(&str) -> Result<()>>,
    progress: &MigrationProgress,
) -> Result<MigratedStore> {
    finish_cutover_with_replace_mode(path, cutover, fault, progress, cfg!(windows))
}

fn finish_cutover_with_replace_mode(
    path: &Path,
    cutover: &PendingCutover,
    fault: Option<fn(&str) -> Result<()>>,
    progress: &MigrationProgress,
    two_step_replace: bool,
) -> Result<MigratedStore> {
    if !(FORMAT_BEFORE_CONTENT_COMPRESSION..=FORMAT).contains(&cutover.to) {
        return Err(error(format!("unsupported cutover target v{}", cutover.to)));
    }
    let staging_v61 = sibling_with_suffix(path, ".migrate-v61");
    let staging_v62 = sibling_with_suffix(path, ".migrate-staging");
    let old_path = sibling_with_suffix(path, ".migrate-old");
    let commit_file = commit_path(path);

    remove_sidecars(path, progress)?;
    migration_fault_point(fault, "after_remove_wal")?;

    if staging_v62.is_file() {
        let staging_digest = file_sha256(&staging_v62, progress)?;
        if staging_digest != cutover.staging_sha256 {
            return Err(error(format!(
                "staged v{} database at {} does not match cutover journal; source backup is preserved at {}",
                cutover.to,
                staging_v62.display(),
                cutover.backup.display()
            )));
        }
        progress.cancel().checkpoint()?;
        if two_step_replace {
            replace_in_two_steps(&staging_v62, path, &old_path, fault, progress)?;
        } else {
            std::fs::rename(&staging_v62, path).map_err(error)?;
            sync_parent_dir(path, progress)?;
            let _ = std::fs::remove_file(&old_path);
        }
    } else if path.is_file() {
        let installed_digest = file_sha256(path, progress)?;
        if installed_digest != cutover.staging_sha256 {
            return Err(error(format!(
                "interrupted migration at {} cannot verify installed database; source backup is preserved at {}",
                path.display(),
                cutover.backup.display()
            )));
        }
        let _ = std::fs::remove_file(&old_path);
    } else {
        return Err(error(format!(
            "interrupted migration at {} is missing both staged and canonical files; source backup is preserved at {}",
            path.display(),
            cutover.backup.display()
        )));
    }

    migration_fault_point(fault, "after_rename")?;

    remove_sidecars(path, progress)?;
    verify_installed_database(path, cutover.to, fault, progress)?;
    remove_sqlite_files(&staging_v61);
    let _ = std::fs::remove_file(&old_path);
    let _ = std::fs::remove_file(startup_note_path(path));
    if let Err(failure) = std::fs::remove_file(&commit_file)
        && failure.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error(failure));
    }
    progress.set_cutover_pending(false);
    sync_parent_dir(path, progress)?;
    progress.report();

    Ok(MigratedStore {
        from: cutover.from,
        to: cutover.to,
        before_bytes: cutover.before_bytes,
        after_bytes: store_bytes(path),
        backup: Some(cutover.backup.clone()),
    })
}

fn sync_file(path: &Path, progress: &MigrationProgress) -> Result<()> {
    let file = File::open(path).map_err(error)?;
    let bytes = file.metadata().map_err(error)?.len();
    let _lease = progress.lease(bytes);
    file.sync_all().map_err(error)
}

fn copy_and_sync(source: &Path, destination: &Path, progress: &MigrationProgress) -> Result<()> {
    progress.cancel().checkpoint()?;
    let bytes = std::fs::metadata(source).map_err(error)?.len();
    {
        let _lease = progress.lease(bytes);
        std::fs::copy(source, destination).map_err(error)?;
    }
    sync_file(destination, progress)
}

fn choose_backup_path(path: &Path, from: u32) -> PathBuf {
    let default = sibling_with_suffix(path, &format!(".v{from}.bak"));
    if !default.exists() {
        return default;
    }
    sibling_with_suffix(
        path,
        &format!(".v{from}.{}.bak", dim_agent_runtime::core::unix_millis()),
    )
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path, progress: &MigrationProgress) -> Result<()> {
    if let Some(parent) = path.parent() {
        let _lease = progress.lease(0);
        File::open(parent)
            .map_err(error)?
            .sync_all()
            .map_err(error)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path, _progress: &MigrationProgress) -> Result<()> {
    Ok(())
}

struct StagingCleanup {
    staging_v61: PathBuf,
    staging_v62: PathBuf,
    commit_file: PathBuf,
    startup_note: PathBuf,
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        remove_sqlite_files(&self.staging_v61);
        if !self.commit_file.exists() {
            remove_sqlite_files(&self.staging_v62);
            let _ = std::fs::remove_file(&self.startup_note);
        }
    }
}

fn copy_table_verbatim(src: &Connection, dest: &Connection, table: &str) -> Result<u64> {
    let mut select = src
        .prepare(&format!("SELECT * FROM \"{table}\""))
        .map_err(error)?;
    let columns = select.column_count();
    let placeholders = vec!["?"; columns].join(",");
    let mut insert = dest
        .prepare(&format!("INSERT INTO \"{table}\" VALUES ({placeholders})"))
        .map_err(error)?;
    let mut rows = select.query([]).map_err(error)?;
    let mut copied = 0u64;
    while let Some(row) = rows.next().map_err(error)? {
        let mut values = Vec::with_capacity(columns);
        for index in 0..columns {
            values.push(row.get::<_, SqlValue>(index).map_err(error)?);
        }
        insert.execute(params_from_iter(&values)).map_err(error)?;
        copied += 1;
    }
    Ok(copied)
}

fn copy_content(src: &Connection, dest: &Connection) -> Result<u64> {
    let mut select = src
        .prepare("SELECT session_id, hash, kind, body FROM timeline_content")
        .map_err(error)?;
    let mut insert = dest
        .prepare(
            "INSERT INTO timeline_content(session_id, hash, kind, body) VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(error)?;
    let mut rows = select.query([]).map_err(error)?;
    let mut copied = 0u64;
    while let Some(row) = rows.next().map_err(error)? {
        let session: String = row.get(0).map_err(error)?;
        let hash_hex: String = row.get(1).map_err(error)?;
        let kind: String = row.get(2).map_err(error)?;
        let body: String = row.get(3).map_err(error)?;
        let hash = decode_hex32(&hash_hex)?;
        insert
            .execute(params![session, &hash[..], kind, body])
            .map_err(error)?;
        copied += 1;
    }
    Ok(copied)
}

fn copy_arrays(src: &Connection, dest: &Connection) -> Result<u64> {
    let mut select = src
        .prepare(
            "SELECT session_id, array_id, element_index, content_ref, array_length \
             FROM timeline_array_elements",
        )
        .map_err(error)?;
    let mut insert = dest
        .prepare(
            "INSERT INTO timeline_array_elements(session_id, array_id, element_index, content_ref, array_length) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(error)?;
    let mut rows = select.query([]).map_err(error)?;
    let mut copied = 0u64;
    while let Some(row) = rows.next().map_err(error)? {
        let session: String = row.get(0).map_err(error)?;
        let array_hex: String = row.get(1).map_err(error)?;
        let element_index: i64 = row.get(2).map_err(error)?;
        let content_hex: String = row.get(3).map_err(error)?;
        let array_length: Option<i64> = row.get(4).map_err(error)?;
        let array_id = decode_hex32(&array_hex)?;
        let content_ref = decode_hex32(&content_hex)?;
        insert
            .execute(params![
                session,
                &array_id[..],
                element_index,
                &content_ref[..],
                array_length
            ])
            .map_err(error)?;
        copied += 1;
    }
    Ok(copied)
}

fn copy_events(src: &Connection, dest: &Connection) -> Result<u64> {
    let mut select = src
        .prepare(
            "SELECT session_id, branch_id, sequence, last_sequence, kind, body, event_id, context_render, context_state \
             FROM timeline_events ORDER BY session_id, branch_id, sequence",
        )
        .map_err(error)?;
    let mut rows = select.query([]).map_err(error)?;
    let mut copied = 0u64;
    while let Some(row) = rows.next().map_err(error)? {
        let session: String = row.get(0).map_err(error)?;
        let branch: String = row.get(1).map_err(error)?;
        let sequence = read_sequence(row, 2).map_err(error)?;
        let last_sequence = read_sequence(row, 3).map_err(error)?;
        let kind: String = row.get(4).map_err(error)?;
        let body: String = row.get(5).map_err(error)?;
        let legacy_id: Option<String> = row.get(6).map_err(error)?;
        let render: i64 = row.get(7).map_err(error)?;
        let state: i64 = row.get(8).map_err(error)?;
        let parsed: Row = serde_json::from_str(&body).map_err(error)?;
        let mut cols = EventColumns::from_row(&kind, &parsed)?;
        if cols.event_id.is_none()
            && let Some(id) = legacy_id
        {
            let (uuid_id, bytes) = encode_event_id(&id);
            cols.uuid_id = uuid_id;
            cols.event_id = Some(bytes);
        }
        let batch_end = cols.batch_end.max(last_sequence);
        insert_timeline_event_row(
            dest,
            &session,
            &branch,
            sequence,
            last_sequence,
            batch_end,
            &kind,
            &body,
            (render != 0, state != 0),
            &cols,
        )?;
        copied += 1;
    }
    Ok(copied)
}

fn copy_snapshots(src: &Connection, dest: &Connection) -> Result<u64> {
    let mut select = src
        .prepare(
            "SELECT session_id, branch_id, sequence, interpreter, event_id, state \
             FROM timeline_snapshots",
        )
        .map_err(error)?;
    let mut insert = dest
        .prepare(
            "INSERT INTO timeline_snapshots(session_id, branch_id, sequence, interpreter, uuid_id, event_id, state) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .map_err(error)?;
    let mut rows = select.query([]).map_err(error)?;
    let mut copied = 0u64;
    while let Some(row) = rows.next().map_err(error)? {
        let session: String = row.get(0).map_err(error)?;
        let branch: String = row.get(1).map_err(error)?;
        let sequence = read_sequence(row, 2).map_err(error)?;
        let interpreter: String = row.get(3).map_err(error)?;
        let event_id: String = row.get(4).map_err(error)?;
        let state: String = row.get(5).map_err(error)?;
        let (uuid_id, bytes) = encode_event_id(&event_id);
        insert
            .execute(params![
                session,
                branch,
                sql_sequence(sequence)?,
                interpreter,
                uuid_id,
                bytes,
                state
            ])
            .map_err(error)?;
        copied += 1;
    }
    Ok(copied)
}

fn copy_or_rebuild_output_ids(src: &Connection, dest: &Connection, from: u32) -> Result<()> {
    if from >= 40 {
        let mut select = src
            .prepare(
                "SELECT session_id, event_id, branch_id, physical_sequence, logical_sequence \
                 FROM timeline_output_ids",
            )
            .map_err(error)?;
        let mut insert = dest
            .prepare(
                "INSERT INTO timeline_output_ids(session_id, uuid_id, event_id, branch_id, physical_sequence, logical_sequence) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(error)?;
        let mut rows = select.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let session: String = row.get(0).map_err(error)?;
            let event_id: String = row.get(1).map_err(error)?;
            let branch: String = row.get(2).map_err(error)?;
            let physical = read_sequence(row, 3).map_err(error)?;
            let logical = read_sequence(row, 4).map_err(error)?;
            let (uuid_id, bytes) = encode_event_id(&event_id);
            insert
                .execute(params![
                    session,
                    uuid_id,
                    bytes,
                    branch,
                    sql_sequence(physical)?,
                    sql_sequence(logical)?
                ])
                .map_err(error)?;
        }
    } else {
        let mut select = dest
            .prepare(
                "SELECT session_id, branch_id, sequence, kind, body \
                 FROM timeline_events WHERE kind IN ('step/text', 'step/thinking') \
                 ORDER BY session_id, branch_id, sequence",
            )
            .map_err(error)?;
        let mut rows = select.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let session: String = row.get(0).map_err(error)?;
            let branch: String = row.get(1).map_err(error)?;
            let physical = read_sequence(row, 2).map_err(error)?;
            let kind: String = row.get(3).map_err(error)?;
            let body: String = row.get(4).map_err(error)?;
            if output_row(&kind) {
                identities::row(dest, &session, &branch, physical, &body, u64::MAX)?;
            }
        }
    }
    Ok(())
}

fn table_count(connection: &Connection, table: &str) -> Result<u64> {
    let count: i64 = connection
        .query_row(&format!("SELECT count(*) FROM \"{table}\""), [], |row| {
            row.get(0)
        })
        .map_err(error)?;
    u64::try_from(count).map_err(error)
}

pub fn migrate_store(path: PathBuf) -> Result<MigratedStore> {
    migrate_store_locked(path, None)
}

#[cfg(feature = "testing")]
pub fn migrate_store_prepare_with_fault(
    path: PathBuf,
    fault: Option<fn(&str) -> Result<()>>,
    progress: Option<ExternalProgress>,
) -> Result<()> {
    let path = resolve_database_path(path)?;
    let _lease = match try_lock_database(&path)? {
        Ok(lease) => lease,
        Err(()) => {
            return Err(error(format!(
                "another process owns the SQLite database: {}",
                path.display()
            )));
        }
    };
    let progress = MigrationProgress::new(progress);
    prepare_store_with_progress(&path, OfflineMigration::Allow, fault, &progress)?;
    Ok(())
}

fn migrate_store_locked(
    path: PathBuf,
    fault: Option<fn(&str) -> Result<()>>,
) -> Result<MigratedStore> {
    let path = resolve_database_path(path)?;
    let _lease = match try_lock_database(&path)? {
        Ok(lease) => lease,
        Err(()) => {
            return Err(error(format!(
                "another process owns the SQLite database: {}",
                path.display()
            )));
        }
    };
    let progress = MigrationProgress::new(None);
    let mut active_cutover = None;
    migrate_store_inner(&path, None, fault, &progress, &mut active_cutover)
}

#[cfg(unix)]
fn free_bytes_at(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut encoded = directory.as_os_str().as_bytes().to_vec();
    encoded.push(0);
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(encoded.as_ptr().cast(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    let stats = unsafe { stats.assume_init() };
    let fragment = if stats.f_frsize == 0 {
        stats.f_bsize
    } else {
        stats.f_frsize
    };
    let block_bytes = u128::from(fragment);
    Some(u64::try_from(u128::from(stats.f_bavail) * block_bytes).unwrap_or(u64::MAX))
}

#[cfg(not(unix))]
fn free_bytes_at(_path: &Path) -> Option<u64> {
    None
}

fn required_migration_bytes(from: u32, before_bytes: u64) -> u64 {
    let staged_copies = if from < LEGACY_V61_FORMAT { 2 } else { 1 };
    before_bytes.saturating_mul(staged_copies + 1)
}

fn require_migration_space(path: &Path, from: u32, before_bytes: u64) -> Result<()> {
    let Some(free) = free_bytes_at(path) else {
        return Ok(());
    };
    let needed = required_migration_bytes(from, before_bytes);
    if free >= needed {
        return Ok(());
    }
    Err(error(format!(
        "migrating the store at {} needs about {} of free disk space for the staged copy and the backup, but only {} is available; free space and run `dimcode daemon migrate`, or move the store to a larger volume",
        path.display(),
        display_bytes(needed),
        display_bytes(free)
    )))
}

fn display_bytes(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MiB", bytes.div_ceil(MIB))
    }
}

fn format_needing_offline_migration(path: &Path) -> Result<Option<u32>> {
    if !path.is_file() {
        return Ok(None);
    }
    let probe = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(error)?;
    probe.busy_timeout(Duration::from_secs(5)).map_err(error)?;
    functions(&probe)?;
    probe.execute_batch("BEGIN").map_err(error)?;
    let actual = schema(&probe)?;
    if actual.is_empty() {
        let _ = probe.execute_batch("COMMIT");
        probe.close().map_err(|(_, failure)| error(failure))?;
        return Ok(None);
    }
    let stored_markers = markers(&probe).unwrap_or_default();
    let version = known_format(&actual, single_marker(&stored_markers));
    let _ = probe.execute_batch("COMMIT");
    probe.close().map_err(|(_, failure)| error(failure))?;
    let Some(version) = version else {
        return Ok(None);
    };
    if version == FORMAT
        || version >= FORMAT_BEFORE_CONTENT_COMPRESSION
        || stored_markers != [i64::from(version)]
    {
        return Ok(None);
    }
    Ok(Some(version))
}

fn migration_fault_point(fault: Option<fn(&str) -> Result<()>>, stage: &'static str) -> Result<()> {
    #[cfg(debug_assertions)]
    if std::env::var("DIM_TEST_MIGRATION_STALL_AT").ok().as_deref() == Some(stage) {
        eprintln!("dim-test-migration-stall: reached {stage}");
        std::thread::park();
    }
    if let Some(fault) = fault {
        fault(stage)?;
    }
    Ok(())
}

pub(super) fn prepare_store_with_progress(
    path: &Path,
    offline_migration: OfflineMigration,
    fault: Option<fn(&str) -> Result<()>>,
    progress: &MigrationProgress,
) -> Result<bool> {
    let pending = has_pending_cutover(path);
    let from = if pending {
        None
    } else {
        format_needing_offline_migration(path)?
    };
    if !pending && from.is_none() {
        return Ok(false);
    }
    if let Some(from) = from
        && !matches!(offline_migration, OfflineMigration::Allow)
        && !matches!(offline_migration, OfflineMigration::ConfirmedFrom(confirmed) if from == confirmed)
    {
        let bytes = store_bytes(path);
        super::sqlite::write_startup_failure(
            path,
            super::sqlite::StartupFailure::MigrationRequired {
                from,
                bytes,
                free_bytes_needed: required_migration_bytes(from, bytes),
            },
        );
        return Err(error("offline migration requires confirmation"));
    }
    let mut active_cutover = None;
    match migrate_store_inner(path, None, fault, progress, &mut active_cutover) {
        Ok(_) => Ok(true),
        Err(failure) => {
            let (from, backup) = match active_cutover {
                Some(cutover) => {
                    let backup = cutover.backup.is_file().then_some(cutover.backup);
                    (backup.is_some().then_some(cutover.from), backup)
                }
                None => (from, None),
            };
            super::sqlite::write_startup_failure(
                path,
                super::sqlite::StartupFailure::MigrationFailed {
                    detail: failure.to_string(),
                    from,
                    backup,
                },
            );
            Err(failure)
        }
    }
}

fn migrate_store_inner(
    path: &Path,
    session_store_id: Option<&str>,
    fault: Option<fn(&str) -> Result<()>>,
    progress: &MigrationProgress,
    active_cutover: &mut Option<PendingCutover>,
) -> Result<MigratedStore> {
    super::binding::needs_binding(path, session_store_id)?;
    migrate_store_run(path, fault, progress, active_cutover)
        .map_err(|failure| progress.interrupted(failure))
}

fn migrate_store_run(
    path: &Path,
    fault: Option<fn(&str) -> Result<()>>,
    progress: &MigrationProgress,
    active_cutover: &mut Option<PendingCutover>,
) -> Result<MigratedStore> {
    progress.cancel().checkpoint()?;

    let resumed = if let Some(pending) = read_pending_cutover(path)? {
        *active_cutover = Some(pending.clone());
        progress.set_cutover_pending(true);
        let resumed = finish_cutover(path, &pending, fault, progress)?;
        if resumed.to == FORMAT {
            return Ok(resumed);
        }
        Some(resumed)
    } else {
        None
    };
    if !path.is_file() {
        return Err(error(format!("No dimcode database at {}", path.display())));
    }

    let before_bytes = store_bytes(path);
    let (from, source_fk_violations) = {
        let mut source = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(error)?;
        progress.watch(&mut source)?;
        source.busy_timeout(Duration::from_secs(5)).map_err(error)?;
        functions(&source)?;
        source.execute_batch("BEGIN").map_err(error)?;
        let actual = schema(&source)?;
        let stored_markers = markers(&source).unwrap_or_default();
        let unsupported = || {
            error(format!(
                "unsupported Timeline storage format at {}; the database was not changed",
                path.display()
            ))
        };
        let from = known_format(&actual, single_marker(&stored_markers)).ok_or_else(unsupported)?;
        if stored_markers != [i64::from(from)] {
            return Err(unsupported());
        }
        if from == FORMAT {
            let _ = source.execute_batch("COMMIT");
            source.close().map_err(|(_, failure)| error(failure))?;
            return Ok(MigratedStore {
                from: FORMAT,
                to: FORMAT,
                before_bytes,
                after_bytes: before_bytes,
                backup: None,
            });
        }
        let fk = {
            let _lease = progress.lease(store_bytes(path));
            violations(&source)?
        };
        let _ = source.execute_batch("COMMIT");
        source.close().map_err(|(_, failure)| error(failure))?;
        (from, fk)
    };

    if from >= FORMAT_BEFORE_CONTENT_COMPRESSION {
        let mut upgraded = Connection::open(path).map_err(error)?;
        progress.watch(&mut upgraded)?;
        functions(&upgraded)?;
        upgraded
            .busy_timeout(Duration::from_secs(5))
            .map_err(error)?;
        upgraded.execute_batch("BEGIN IMMEDIATE").map_err(error)?;
        upgrade_additive_format_in_place(&upgraded, from)?;
        {
            let _lease = progress.lease(store_bytes(path));
            upgraded.execute_batch("COMMIT").map_err(error)?;
        }
        if known_format(&schema(&upgraded)?, Some(i64::from(FORMAT))) != Some(FORMAT) {
            return Err(error(
                "in-place migrated native store has an unexpected schema",
            ));
        }
        {
            let _lease = progress.lease(store_bytes(path));
            let _ = upgraded.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
        upgraded.close().map_err(|(_, failure)| error(failure))?;
        return Ok(MigratedStore {
            from: resumed.as_ref().map_or(from, |prior| prior.from),
            to: FORMAT,
            before_bytes: resumed
                .as_ref()
                .map_or(before_bytes, |prior| prior.before_bytes),
            after_bytes: store_bytes(path),
            backup: resumed.and_then(|prior| prior.backup),
        });
    }

    let staging_v61 = sibling_with_suffix(path, ".migrate-v61");
    let staging_v62 = sibling_with_suffix(path, ".migrate-staging");
    let commit_file = commit_path(path);
    let startup_note = startup_note_path(path);
    remove_sqlite_files(&staging_v61);
    remove_sqlite_files(&staging_v62);
    let _cleanup = StagingCleanup {
        staging_v61: staging_v61.clone(),
        staging_v62: staging_v62.clone(),
        commit_file,
        startup_note,
    };

    require_migration_space(path, from, before_bytes)?;
    let heartbeat = MigrationHeartbeat::start(path, from);

    let v61_source_path = if from < LEGACY_V61_FORMAT {
        copy_and_sync(path, &staging_v61, progress)?;
        let source_wal = wal_path(path);
        if source_wal.is_file() {
            copy_and_sync(&source_wal, &wal_path(&staging_v61), progress)?;
        }
        let mut staged = Connection::open(&staging_v61).map_err(error)?;
        progress.watch(&mut staged)?;
        functions(&staged)?;
        staged.busy_timeout(Duration::from_secs(5)).map_err(error)?;
        staged
            .pragma_update(None, "foreign_keys", false)
            .map_err(error)?;
        staged.execute_batch("BEGIN IMMEDIATE").map_err(error)?;
        let actual = schema(&staged)?;
        upgrade_legacy_to_v61(&staged, &actual, from, path)?;
        {
            let _lease = progress.lease(store_bytes(&staging_v61));
            staged.execute_batch("COMMIT").map_err(error)?;
        }
        {
            let _lease = progress.lease(store_bytes(&staging_v61));
            let _ = staged.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
        staged.close().map_err(|(_, failure)| error(failure))?;
        staging_v61.as_path()
    } else {
        path
    };

    let mut dest = Connection::open(&staging_v62).map_err(error)?;
    progress.watch(&mut dest)?;
    functions(&dest)?;
    dest.busy_timeout(Duration::from_secs(5)).map_err(error)?;
    dest.pragma_update(None, "journal_mode", "OFF")
        .map_err(error)?;
    dest.pragma_update(None, "synchronous", "OFF")
        .map_err(error)?;
    dest.pragma_update(None, "foreign_keys", false)
        .map_err(error)?;
    dest.pragma_update(None, "cache_size", -16384)
        .map_err(error)?;
    dest.pragma_update(None, "temp_store", "MEMORY")
        .map_err(error)?;

    let all_schema: Vec<(&str, &str)> = SCHEMA
        .iter()
        .chain(text::SCHEMA)
        .chain(members::SCHEMA)
        .chain(members::INDEXES)
        .chain(arrays::SCHEMA)
        .chain(identities::SCHEMA)
        .copied()
        .collect();

    for (_, sql) in all_schema
        .iter()
        .filter(|(_, sql)| sql.starts_with("CREATE TABLE "))
    {
        dest.execute_batch(sql).map_err(error)?;
    }
    dest.execute("INSERT INTO agent_store_format VALUES (?1)", [FORMAT])
        .map_err(error)?;

    let (events_copied, content_copied, arrays_copied, snapshots_copied) = {
        let mut src = Connection::open_with_flags(
            v61_source_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(error)?;
        progress.watch(&mut src)?;
        src.busy_timeout(Duration::from_secs(5)).map_err(error)?;
        functions(&src)?;
        src.execute_batch("BEGIN").map_err(error)?;

        dest.execute_batch("BEGIN IMMEDIATE").map_err(error)?;
        for (name, sql) in &all_schema {
            if sql.starts_with("CREATE TABLE ") && !TRANSFORMED_TABLES.contains(name) {
                copy_table_verbatim(&src, &dest, name)?;
            }
        }
        let content_copied = copy_content(&src, &dest)?;
        let arrays_copied = copy_arrays(&src, &dest)?;
        let events_copied = copy_events(&src, &dest)?;
        let snapshots_copied = copy_snapshots(&src, &dest)?;
        copy_or_rebuild_output_ids(&src, &dest, from)?;
        {
            let _lease = progress.lease(store_bytes(&staging_v62));
            dest.execute_batch("COMMIT").map_err(error)?;
        }

        let _ = src.execute_batch("COMMIT");
        src.close().map_err(|(_, failure)| error(failure))?;
        (
            events_copied,
            content_copied,
            arrays_copied,
            snapshots_copied,
        )
    };

    migration_fault_point(fault, "after_copy")?;
    progress.cancel().checkpoint()?;

    dest.execute_batch("BEGIN IMMEDIATE").map_err(error)?;
    for (_, sql) in all_schema
        .iter()
        .filter(|(_, sql)| !sql.starts_with("CREATE TABLE "))
    {
        dest.execute_batch(sql).map_err(error)?;
    }
    for (_, sql) in DERIVED_INDEXES {
        dest.execute_batch(sql).map_err(error)?;
    }
    {
        let _lease = progress.lease(store_bytes(&staging_v62));
        dest.execute_batch("COMMIT").map_err(error)?;
    }

    heartbeat.enter(UpgradeStage::Index);
    dest.execute_batch("BEGIN IMMEDIATE").map_err(error)?;
    text::backfill(&dest)?;
    {
        let _lease = progress.lease(store_bytes(&staging_v62));
        dest.execute_batch("COMMIT").map_err(error)?;
    }

    heartbeat.enter(UpgradeStage::Verify);

    if known_format(&schema(&dest)?, Some(i64::from(FORMAT))) != Some(FORMAT)
        || markers(&dest)? != [i64::from(FORMAT)]
    {
        return Err(error("migrated native store has an unexpected schema"));
    }
    let verify_bytes = store_bytes(&staging_v62);
    let counted = |table: &str| -> Result<u64> {
        let _lease = progress.lease(verify_bytes);
        table_count(&dest, table)
    };
    if counted("timeline_events")? != events_copied
        || counted("timeline_content")? != content_copied
        || counted("timeline_array_elements")? != arrays_copied
        || counted("timeline_snapshots")? != snapshots_copied
    {
        return Err(error(
            "migrated native store row counts disagree with source",
        ));
    }
    let integrity: Vec<String> = {
        let _lease = progress.lease(verify_bytes);
        dest.prepare("PRAGMA integrity_check")
            .map_err(error)
            .and_then(|mut check| {
                check
                    .query_map([], |row| row.get(0))
                    .map_err(error)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(error)
            })?
    };
    if integrity != ["ok"] {
        return Err(error(format!(
            "migrated native store failed integrity_check: {}",
            integrity.join("; ")
        )));
    }
    let dest_violations = {
        let _lease = progress.lease(verify_bytes);
        violations(&dest)?
    };
    if let Some((table, parent, before, after)) = grew(dest_violations, &source_fk_violations) {
        return Err(error(format!(
            "the migrated store for {} holds {after} rows of {table} that name no {parent}, against {before} before migration; the database was preserved",
            path.display()
        )));
    }
    reclaim::verify_all_sessions(&dest)?;
    for (table, where_clause) in [
        ("timeline_events", "WHERE event_id IS NOT NULL"),
        ("timeline_snapshots", ""),
        ("timeline_output_ids", ""),
    ] {
        let bad: i64 = dest
            .query_row(
                &format!(
                    "SELECT count(*) FROM {table} {where_clause} {}",
                    if where_clause.is_empty() {
                        "WHERE compact_decode_id(uuid_id, event_id) IS NULL"
                    } else {
                        "AND compact_decode_id(uuid_id, event_id) IS NULL"
                    }
                ),
                [],
                |row| row.get(0),
            )
            .map_err(error)?;
        if bad != 0 {
            return Err(error(format!(
                "migrated {table} contains {bad} undecodable binary event_id rows"
            )));
        }
    }

    dest.flush_prepared_statement_cache();
    {
        let _lease = progress.lease(verify_bytes);
        dest.pragma_update(None, "journal_mode", "WAL")
            .map_err(error)?;
    }
    dest.pragma_update(None, "synchronous", "FULL")
        .map_err(error)?;
    dest.pragma_update(None, "wal_autocheckpoint", 0)
        .map_err(error)?;
    dest.pragma_update(None, "journal_size_limit", WAL_LIMIT_BYTES)
        .map_err(error)?;
    dest.pragma_update(None, "foreign_keys", true)
        .map_err(error)?;
    #[cfg(target_os = "macos")]
    dest.pragma_update(None, "fullfsync", true).map_err(error)?;
    dest.close().map_err(|(_, failure)| error(failure))?;

    sync_file(&staging_v62, progress)?;
    let _ = std::fs::remove_file(wal_path(&staging_v62));
    let _ = std::fs::remove_file(shm_path(&staging_v62));

    let staging_sha256 = file_sha256(&staging_v62, progress)?;

    migration_fault_point(fault, "before_swap")?;
    progress.cancel().checkpoint()?;

    let backup_path = choose_backup_path(path, from);
    copy_and_sync(path, &backup_path, progress)?;
    let source_wal = wal_path(path);
    if source_wal.is_file() {
        copy_and_sync(&source_wal, &wal_path(&backup_path), progress)?;
    }
    sync_parent_dir(&backup_path, progress)?;

    let pending = PendingCutover {
        from,
        to: FORMAT,
        before_bytes,
        backup: backup_path,
        staging_sha256,
    };
    drop(heartbeat);
    write_pending_cutover(path, &pending, progress, active_cutover)?;
    migration_fault_point(fault, "after_commit_marker")?;

    finish_cutover(path, &pending, fault, progress)
}

#[cfg(test)]
#[test]
fn the_migration_heartbeat_reports_progress_until_the_migration_finishes() {
    use std::time::Instant;

    let directory = std::env::temp_dir().join(format!("dim-heartbeat-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("dimcode.sqlite");
    let note = startup_note_path(&path);
    let prefix = format!("store-upgrade from=61 to={FORMAT} progress=");
    let counter = || {
        std::fs::read_to_string(&note).ok().and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix(prefix.as_str()))
                .and_then(|rest| rest.split_once(' '))
                .and_then(|(counter, _)| counter.parse::<u64>().ok())
        })
    };

    let heartbeat = MigrationHeartbeat::start(&path, 61);
    std::thread::sleep(HEARTBEAT_INTERVAL);
    heartbeat.enter(UpgradeStage::Index);

    let mut first = None;
    let mut advanced = false;
    let deadline = Instant::now() + HEARTBEAT_INTERVAL * 4;
    let mut stages = Vec::new();
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&note)
            && let Some(line) = text.lines().find(|line| line.starts_with("store-upgrade "))
        {
            stages.push(line.to_owned());
        }
        if let Some(current) = counter() {
            let start = *first.get_or_insert(current);
            advanced |= current > start;
        }
        std::thread::sleep(HEARTBEAT_INTERVAL / 4);
    }
    assert!(advanced, "the heartbeat must keep advancing the counter");
    assert!(
        stages.iter().any(|line| line.ends_with("stage=index")),
        "the heartbeat must report the stage the migration entered: {stages:?}"
    );

    drop(heartbeat);
    let settled = counter().expect("the last heartbeat write stays readable");
    std::thread::sleep(HEARTBEAT_INTERVAL * 2);
    assert_eq!(
        counter(),
        Some(settled),
        "a finished migration must stop writing progress"
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

#[cfg(test)]
#[test]
fn a_watched_connection_reports_progress_while_sqlite_works() {
    let external = ExternalProgress::testing();
    let progress = MigrationProgress::new(Some(external.clone()));
    let mut connection = Connection::open_in_memory().unwrap();
    progress.watch(&mut connection).unwrap();
    assert_eq!(
        external.last(),
        None,
        "a connection that has not run anything must not report progress"
    );

    let heavy_query = "WITH RECURSIVE count(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM count WHERE x < 200000) SELECT count(*) FROM count;";
    connection.execute_batch(heavy_query).unwrap();
    assert!(
        external.last().is_some(),
        "a long running statement must renew the watchdog through the progress handler"
    );

    progress.unwatch(&mut connection).unwrap();
    let settled = external.last();
    connection.execute_batch(heavy_query).unwrap();
    assert_eq!(
        external.last(),
        settled,
        "an unwatched connection must stop reporting progress"
    );
}

#[cfg(test)]
#[test]
fn copy_and_sync_reports_progress_and_preserves_the_copy() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.bin");
    let contents: Vec<u8> = (0..256 * 1024u32)
        .map(|index| (index % 251) as u8)
        .collect();
    std::fs::write(&source, &contents).unwrap();
    let external = ExternalProgress::testing();
    let progress = MigrationProgress::new(Some(external.clone()));

    let destination = directory.path().join("destination.bin");
    copy_and_sync(&source, &destination, &progress).unwrap();

    assert!(
        external.last().is_some(),
        "copying a file must renew the watchdog through its lease"
    );
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        contents,
        "the copy must be byte identical"
    );
}

#[cfg(test)]
#[test]
fn a_cancelled_migration_aborts_watched_statements_at_once() {
    let progress = MigrationProgress::with_cancel(
        Some(ExternalProgress::testing()),
        MigrationCancel::default(),
    );
    let mut connection = Connection::open_in_memory().unwrap();
    progress.watch(&mut connection).unwrap();

    progress.cancel().cancel();
    let outcome = connection.execute_batch(
        "WITH RECURSIVE count(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM count WHERE x < 100000000) SELECT count(*) FROM count;",
    );
    let failure = outcome.expect_err("a cancelled migration must abort its statements");
    assert!(
        matches!(failure, rusqlite::Error::SqliteFailure(_, _)),
        "the abort must come from sqlite interrupting the statement: {failure:?}"
    );
    assert!(
        progress.cancel().checkpoint().is_err(),
        "a latched cancellation must keep failing later checkpoints"
    );
}

#[cfg(test)]
#[test]
fn copy_and_sync_refuses_to_start_when_already_cancelled() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.bin");
    let destination = directory.path().join("destination.bin");
    std::fs::write(&source, b"source-bytes").unwrap();

    let cancel = MigrationCancel::default();
    cancel.cancel();
    let progress = MigrationProgress::with_cancel(None, cancel);
    let failure = copy_and_sync(&source, &destination, &progress)
        .expect_err("a pre-cancelled copy must fail before starting");
    assert!(
        failure.to_string().contains("cancelled"),
        "the failure must report cancellation: {failure}"
    );
    assert!(
        !destination.exists(),
        "a pre-cancelled copy must not create the destination file"
    );
}

#[cfg(test)]
#[test]
fn cancel_does_not_block_on_a_closing_connection_interrupt_lock() {
    let cancel = MigrationCancel::default();
    let progress = MigrationProgress::with_cancel(None, cancel.clone());
    let mut connection = Connection::open_in_memory().unwrap();
    progress.watch(&mut connection).unwrap();

    let gate = Arc::new((Mutex::new((false, false)), std::sync::Condvar::new()));
    struct HoldOnDrop(Arc<(Mutex<(bool, bool)>, std::sync::Condvar)>);
    impl HoldOnDrop {
        fn keep(&self) -> i64 {
            1
        }
    }
    impl Drop for HoldOnDrop {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            let mut state = lock.lock().unwrap();
            state.0 = true;
            cv.notify_all();
            while !state.1 {
                state = cv.wait(state).unwrap();
            }
        }
    }
    struct ReleaseOnDrop(Arc<(Mutex<(bool, bool)>, std::sync::Condvar)>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            let mut state = lock.lock().unwrap();
            state.1 = true;
            cv.notify_all();
        }
    }
    let release = ReleaseOnDrop(gate.clone());
    let hold = HoldOnDrop(gate.clone());
    connection
        .create_scalar_function(
            "dim_test_hold_close",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            move |_| Ok(hold.keep()),
        )
        .unwrap();

    let closer = std::thread::spawn(move || {
        connection.close().unwrap();
    });
    {
        let (lock, cv) = &*gate;
        let mut state = lock.lock().unwrap();
        while !state.0 {
            state = cv.wait(state).unwrap();
        }
    }

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let cancelling = cancel.clone();
    let caller = std::thread::spawn(move || {
        cancelling.cancel();
        let _ = done_tx.send(());
    });
    let returned = done_rx.recv_timeout(Duration::from_millis(300));
    let latched = cancel.is_cancelled();
    drop(release);
    closer.join().unwrap();
    caller.join().unwrap();

    assert!(
        returned.is_ok(),
        "cancel() must return without waiting on a closing connection's interrupt lock"
    );
    assert!(
        latched,
        "cancel() must latch the cancelled flag immediately"
    );
}

#[cfg(test)]
#[tokio::test]
async fn two_step_replace_cancels_between_renames_and_recovers_on_restart() {
    static BETWEEN_RENAMES_CANCEL: Mutex<Option<MigrationCancel>> = Mutex::new(None);
    static REACHED_BETWEEN_RENAMES: AtomicBool = AtomicBool::new(false);

    struct ResetSlot;
    impl Drop for ResetSlot {
        fn drop(&mut self) {
            *BETWEEN_RENAMES_CANCEL.lock().unwrap() = None;
            REACHED_BETWEEN_RENAMES.store(false, Ordering::SeqCst);
        }
    }

    fn cancel_between_renames(stage: &str) -> Result<()> {
        if stage == "between_renames" {
            REACHED_BETWEEN_RENAMES.store(true, Ordering::SeqCst);
            if let Some(cancel) = BETWEEN_RENAMES_CANCEL.lock().unwrap().as_ref() {
                cancel.cancel();
            }
        }
        Ok(())
    }

    let directory = tempfile::tempdir().unwrap();
    let built = directory.path().join("built.sqlite");
    let seed = super::sqlite::SqliteStorage::open(built.clone()).unwrap();
    seed.close().await.unwrap();

    let path = directory.path().join("dimcode.sqlite");
    let staging = sibling_with_suffix(&path, ".migrate-staging");
    let old_path = sibling_with_suffix(&path, ".migrate-old");
    let backup = sibling_with_suffix(&path, ".v61.bak");
    std::fs::copy(&built, &staging).unwrap();
    let canonical_sentinel = b"pre-cutover-canonical-store";
    std::fs::write(&path, canonical_sentinel).unwrap();
    std::fs::write(&backup, canonical_sentinel).unwrap();

    let staging_sha256 = file_sha256(&staging, &MigrationProgress::new(None)).unwrap();
    let pending = PendingCutover {
        from: LEGACY_V61_FORMAT,
        to: FORMAT,
        before_bytes: canonical_sentinel.len() as u64,
        backup: backup.clone(),
        staging_sha256,
    };
    let mut active_cutover = None;
    write_pending_cutover(
        &path,
        &pending,
        &MigrationProgress::new(None),
        &mut active_cutover,
    )
    .unwrap();
    assert!(active_cutover.is_some());

    let cancel = MigrationCancel::default();
    let _reset = ResetSlot;
    *BETWEEN_RENAMES_CANCEL.lock().unwrap() = Some(cancel.clone());
    REACHED_BETWEEN_RENAMES.store(false, Ordering::SeqCst);

    let progress = MigrationProgress::with_cancel(None, cancel.clone());
    let outcome = finish_cutover_with_replace_mode(
        &path,
        &pending,
        Some(cancel_between_renames),
        &progress,
        true,
    );
    let failure = outcome.expect_err("cancellation between the two renames must abort cutover");
    assert!(
        REACHED_BETWEEN_RENAMES.load(Ordering::SeqCst),
        "two-step replacement must invoke the between_renames point"
    );
    assert!(
        cancel.is_cancelled(),
        "the between_renames hook must latch cancellation"
    );
    assert!(
        failure.to_string().contains("cancelled"),
        "the abort must come from the cancellation checkpoint: {failure}"
    );
    assert!(
        !path.exists(),
        "cancellation between renames must not install the staged database at the canonical path"
    );
    assert_eq!(
        std::fs::read(&old_path).unwrap(),
        canonical_sentinel,
        "the first rename must have moved the original canonical file to .migrate-old"
    );
    assert!(
        staging.is_file(),
        "cancellation between renames must leave the staged database in place for recovery"
    );
    assert!(
        commit_path(&path).is_file(),
        "the cutover journal must remain on disk until recovery finishes"
    );
    assert_eq!(
        std::fs::read(&backup).unwrap(),
        canonical_sentinel,
        "the pre-migration backup must stay intact"
    );

    let persisted = read_pending_cutover(&path)
        .unwrap()
        .expect("cutover journal must remain readable after between-renames cancellation");
    let recovered = finish_cutover_with_replace_mode(
        &path,
        &persisted,
        None,
        &MigrationProgress::new(None),
        true,
    )
    .expect("restarting two-step cutover from the mid-rename state must recover");
    assert_eq!(recovered.from, LEGACY_V61_FORMAT);
    assert_eq!(recovered.to, FORMAT);
    assert_eq!(recovered.backup, Some(backup.clone()));
    assert!(
        path.is_file(),
        "recovery must install the staged database at the canonical path"
    );
    assert!(
        !staging.exists(),
        "recovery must consume the staged database"
    );
    assert!(
        !old_path.exists(),
        "recovery must clean up .migrate-old after installing the new database"
    );
    assert!(
        !commit_path(&path).exists(),
        "recovery must remove the cutover journal once installation succeeds"
    );
    assert_eq!(
        std::fs::read(&backup).unwrap(),
        canonical_sentinel,
        "recovery must preserve the pre-migration backup"
    );

    let reopened = super::sqlite::SqliteStorage::open(path.clone())
        .expect("the recovered canonical store must open cleanly");
    reopened.close().await.unwrap();
}
