//! Traffic observed in Kova's active Mihomo snapshots, grouped by UTC calendar day.
//! A connection that closes between snapshots may have bytes we never see.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kova_core::compat::CoreKind;
use kova_core::subscription::UserInfo;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use super::Engine;
use crate::Result;
use crate::mihomo_api::{HistorySnapshot, Mihomo};
use crate::store::{Profile, Source, now, write_atomic};

const FILE: &str = "traffic-history.json";
const MAX_FILE_BYTES: u64 = 512 * 1024;
const MAX_PROGRAMS_PER_DAY: usize = 64;
const MAX_PROGRAM_BYTES: usize = 96;
const MAX_PROVIDERS: usize = 64;
const DAY: i64 = 86_400;
const RETAIN_DAYS: i64 = 30;
const POLL: Duration = Duration::from_secs(10);
const QUIET_POLL: Duration = Duration::from_secs(20);
const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_GAP: Duration = Duration::from_secs(45);
const MIN_RATE_SPAN: i64 = 6 * 3_600;
const MAX_RATE_SPAN: i64 = 7 * DAY;
const MAX_SAMPLE_AGE: i64 = 2 * DAY;
const MAX_EXHAUSTION_TIMESTAMP: i64 = 253_402_300_799;

#[derive(Debug, Serialize)]
pub struct TrafficHistoryReport {
    pub days: Vec<TrafficHistoryDay>,
    pub estimate: Option<TrafficExhaustionEstimate>,
}

#[derive(Debug, Serialize)]
pub struct TrafficHistoryDay {
    /// Unix seconds at midnight UTC.
    pub day: i64,
    pub upload: u64,
    pub download: u64,
    pub programs: Vec<TrafficHistoryProgram>,
}

#[derive(Debug, Serialize)]
pub struct TrafficHistoryProgram {
    pub name: Option<String>,
    pub upload: u64,
    pub download: u64,
}

#[derive(Debug, Serialize)]
pub struct TrafficExhaustionEstimate {
    pub profile_name: String,
    /// Unix seconds, projected from the provider's most recent usage reports.
    pub exhausted_at: i64,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Bytes {
    upload: u64,
    download: u64,
}

impl Bytes {
    fn since(self, before: Self) -> Option<Self> {
        Some(Self {
            upload: self.upload.checked_sub(before.upload)?,
            download: self.download.checked_sub(before.download)?,
        })
    }

    fn add(&mut self, other: Self) {
        self.upload = self.upload.saturating_add(other.upload);
        self.download = self.download.saturating_add(other.download);
    }

    fn total(self) -> u128 {
        u128::from(self.upload) + u128::from(self.download)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Day {
    programs: BTreeMap<String, Bytes>,
    unknown: Bytes,
}

impl Day {
    fn add_program(&mut self, program: String, bytes: Bytes) {
        if self.programs.len() < MAX_PROGRAMS_PER_DAY || self.programs.contains_key(&program) {
            self.programs.entry(program).or_default().add(bytes);
        } else {
            self.unknown.add(bytes);
        }
    }

    fn add_interval(&mut self, total: Bytes, after: &Frame, before: &Frame) {
        let (Some(after_sockets), Some(before_sockets)) = (&after.sockets, &before.sockets) else {
            // The first complete frame after a gap can include bytes already counted.
            self.unknown.add(total);
            return;
        };
        let mut programs: BTreeMap<String, Bytes> = BTreeMap::new();
        let (mut measured_upload, mut measured_download) = (0u128, 0u128);
        for (id, socket) in after_sockets {
            let Some(name) = &socket.program else { continue };
            let bytes = match before_sockets.get(id) {
                Some(old) if old.start == socket.start => socket.bytes.since(old.bytes),
                Some(_) => None,
                None => Some(socket.bytes),
            };
            if let Some(bytes) = bytes.filter(|b| b.total() != 0) {
                measured_upload += u128::from(bytes.upload);
                measured_download += u128::from(bytes.download);
                programs.entry(name.clone()).or_default().add(bytes);
            }
        }

        // A socket snapshot can disagree with the global counters. Only attribute a
        // direction when all its measured program bytes fit within the global delta.
        let upload_fits = measured_upload <= u128::from(total.upload);
        let download_fits = measured_download <= u128::from(total.download);
        let mut unknown = total;
        for (program, mut bytes) in programs {
            if !upload_fits {
                bytes.upload = 0;
            }
            if !download_fits {
                bytes.download = 0;
            }
            unknown.upload -= bytes.upload;
            unknown.download -= bytes.download;
            if bytes.total() != 0 {
                self.add_program(program, bytes);
            }
        }
        self.unknown.add(unknown);
    }

    fn report(&self, day: i64) -> TrafficHistoryDay {
        let mut total = self.unknown;
        let mut programs = Vec::new();
        for (name, bytes) in &self.programs {
            total.add(*bytes);
            programs.push(TrafficHistoryProgram {
                name: Some(name.clone()),
                upload: bytes.upload,
                download: bytes.download,
            });
        }
        if self.unknown.total() != 0 {
            programs.push(TrafficHistoryProgram {
                name: None,
                upload: self.unknown.upload,
                download: self.unknown.download,
            });
        }
        programs.sort_by_key(|p| std::cmp::Reverse(u128::from(p.upload) + u128::from(p.download)));
        TrafficHistoryDay {
            day,
            upload: total.upload,
            download: total.download,
            programs,
        }
    }
}

fn day_of(at: i64) -> i64 {
    at.div_euclid(DAY) * DAY
}

fn retained_days(at: i64) -> std::ops::RangeInclusive<i64> {
    let end = day_of(at);
    end - (RETAIN_DAYS - 1) * DAY..=end
}

fn program_name(value: &str) -> Option<String> {
    // Mihomo usually supplies an executable name, while some platforms return a path.
    if value.contains("://") {
        return None;
    }
    let name = value.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty()
        || name.len() > MAX_PROGRAM_BYTES
        || !name.chars().any(char::is_alphabetic)
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, ':' | '?' | '*' | '<' | '>' | '|' | '"' | '@' | '#' | '%' | '='))
        || name.parse::<std::net::IpAddr>().is_ok()
    {
        return None;
    }
    // Windows names match case-insensitively. Keep the executable's casing elsewhere.
    let name = if cfg!(windows) {
        name.to_ascii_lowercase()
    } else {
        name.to_string()
    };
    Some(name)
}

struct Socket {
    start: String,
    program: Option<String>,
    bytes: Bytes,
}

struct Frame {
    run: u64,
    wall: i64,
    tick: Instant,
    total: Bytes,
    sockets: Option<HashMap<String, Socket>>,
}

impl Frame {
    fn new(run: u64, wall: i64, tick: Instant, snapshot: HistorySnapshot) -> Self {
        Self {
            run,
            wall,
            tick,
            total: Bytes {
                upload: snapshot.upload_total,
                download: snapshot.download_total,
            },
            sockets: snapshot.connections.map(|connections| {
                connections
                    .into_iter()
                    .map(|(id, c)| {
                        (
                            id,
                            Socket {
                                start: c.start,
                                program: program_name(&c.process),
                                bytes: Bytes {
                                    upload: c.upload,
                                    download: c.download,
                                },
                            },
                        )
                    })
                    .collect()
            }),
        }
    }

    fn delta(&self, before: &Self) -> Option<Bytes> {
        let gap = self.tick.checked_duration_since(before.tick)?;
        let wall_gap = self.wall - before.wall;
        if self.run != before.run || gap > MAX_GAP || wall_gap < 0 || wall_gap.abs_diff(gap.as_secs() as i64) > 5 {
            return None;
        }
        self.total.since(before.total)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct ProviderSample {
    at: i64,
    used: Bytes,
    limit: u64,
    expire: Option<i64>,
}

impl ProviderSample {
    fn from_usage(at: i64, usage: &UserInfo) -> Option<Self> {
        (usage.total > 0).then_some(Self {
            at,
            used: Bytes {
                upload: usage.upload,
                download: usage.download,
            },
            limit: usage.total,
            expire: usage.expire,
        })
    }

    fn same_cycle(self, earlier: Self) -> bool {
        self.limit == earlier.limit && self.expire == earlier.expire && self.used.since(earlier.used).is_some()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct ProviderTrend {
    first: ProviderSample,
    latest: ProviderSample,
}

impl ProviderTrend {
    fn update(&mut self, reading: ProviderSample) {
        if reading.at < self.latest.at || !reading.same_cycle(self.latest) {
            self.first = reading;
        } else if reading.at > self.latest.at && reading.at - self.first.at > MAX_RATE_SPAN {
            self.first = self.latest;
        }
        self.latest = reading;
    }

    fn exhausted_at(&self, at: i64, usage: &UserInfo) -> Option<i64> {
        let latest = self.latest;
        let span = latest.at.checked_sub(self.first.at)?;
        let age = at.checked_sub(latest.at)?;
        let confirmed = ProviderSample::from_usage(latest.at, usage)?;
        if !(MIN_RATE_SPAN..=MAX_RATE_SPAN).contains(&span)
            || !(0..=MAX_SAMPLE_AGE).contains(&age)
            || !latest.same_cycle(self.first)
            || !confirmed.same_cycle(latest)
            || confirmed.used != latest.used
        {
            return None;
        }
        let increase = latest.used.since(self.first.used)?.total();
        let remaining = u128::from(latest.limit).checked_sub(latest.used.total())?;
        if increase == 0 || remaining == 0 {
            return None;
        }
        let seconds = i64::try_from((remaining * span as u128).div_ceil(increase)).ok()?;
        let exhausted_at = latest.at.checked_add(seconds)?;
        (exhausted_at > at && exhausted_at <= MAX_EXHAUSTION_TIMESTAMP && latest.expire.is_none_or(|expire| exhausted_at < expire))
            .then_some(exhausted_at)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Stored {
    days: BTreeMap<i64, Day>,
    providers: BTreeMap<String, ProviderTrend>,
}

impl Stored {
    fn prune(&mut self, at: i64) -> bool {
        let days = retained_days(at);
        let before = self.days.len() + self.providers.len();
        self.days.retain(|day, _| days.contains(day));
        self.providers
            .retain(|_, t| t.first.at >= *days.start() && (t.first.at..=at).contains(&t.latest.at));
        before != self.days.len() + self.providers.len()
    }

    fn bounded(&self) -> bool {
        self.days.len() <= RETAIN_DAYS as usize
            && self.providers.len() <= MAX_PROVIDERS
            && self.days.iter().all(|(date, day)| {
                date.rem_euclid(DAY) == 0
                    && day.programs.len() <= MAX_PROGRAMS_PER_DAY
                    && day.programs.keys().all(|name| program_name(name).as_ref() == Some(name))
            })
            && self.providers.keys().all(|id| profile_id(id))
    }
}

fn profile_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

#[derive(Default)]
struct State {
    stored: Stored,
    frame: Option<Frame>,
    generation: u64,
    revision: u64,
    dirty: bool,
    saving: bool,
}

impl State {
    fn changed(&mut self) {
        self.dirty = true;
        self.revision = self.revision.wrapping_add(1);
    }

    fn prune(&mut self, at: i64) {
        if self.stored.prune(at) {
            self.changed();
        }
    }
}

struct LocalFile {
    root: PathBuf,
    legacy_root: Option<PathBuf>,
}

impl LocalFile {
    fn new(root: PathBuf, data_root: &Path) -> io::Result<Self> {
        let mut directory = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        directory.recursive(true).create(&root)?;
        let legacy_root = (fs::canonicalize(&root)? != fs::canonicalize(data_root)?).then(|| data_root.to_path_buf());
        Ok(Self { root, legacy_root })
    }

    fn load(&self) -> io::Result<State> {
        let mut state = State::default();
        let file = match File::open(self.root.join(FILE)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(state),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 <= MAX_FILE_BYTES
            && let Some(stored) = serde_json::from_slice::<Stored>(&bytes).ok().filter(Stored::bounded)
        {
            state.stored = stored;
            state.prune(now());
        } else {
            state.changed();
        }
        Ok(state)
    }

    fn save(&self, data: &Stored) -> io::Result<()> {
        let path = self.root.join(FILE);
        if data.days.is_empty() && data.providers.is_empty() {
            return remove_if_present(&path);
        }
        let bytes = serde_json::to_vec(data)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(io::Error::other("traffic history exceeded its storage limit"));
        }
        write_atomic(&path, &bytes)
    }

    fn delete(&self) -> io::Result<()> {
        if let Some(root) = &self.legacy_root {
            clear_temporary(root)?;
            remove_if_present(&root.join(FILE))?;
        }
        clear_temporary(&self.root)?;
        remove_if_present(&self.root.join(FILE))
    }
}

pub(super) struct History {
    file: std::result::Result<LocalFile, String>,
    state: Mutex<State>,
    // Order file operations with explicit deletion. No filesystem operation holds state.
    disk: Mutex<()>,
}

impl History {
    pub(super) fn open(history_root: Option<PathBuf>, data_root: &Path) -> Arc<Self> {
        let mut state = State::default();
        let file = history_root
            .ok_or_else(|| "device-local traffic history storage is unavailable".to_string())
            .and_then(|root| {
                LocalFile::new(root, data_root)
                    .and_then(|file| {
                        state = file.load()?;
                        if let Err(e) = clear_temporary(&file.root) {
                            tracing::warn!("could not remove temporary traffic history: {e}");
                        }
                        Ok(file)
                    })
                    .map_err(|e| format!("could not open device-local traffic history: {e}"))
            });
        Arc::new(Self {
            file,
            state: Mutex::new(state),
            disk: Mutex::new(()),
        })
    }

    fn file(&self) -> Result<&LocalFile> {
        self.file.as_ref().map_err(|e| crate::Error::Other(e.clone()))
    }

    pub(super) fn generation(&self) -> u64 {
        self.state.lock().unwrap().generation
    }

    fn observe(&self, generation: u64, frame: Option<Frame>) {
        let mut state = self.state.lock().unwrap();
        if state.generation != generation {
            return;
        }
        let at = now();
        state.prune(at);
        if let (Some(before), Some(after)) = (state.frame.take(), frame.as_ref())
            && let Some(total) = after.delta(&before).filter(|b| b.total() != 0)
            && retained_days(at).contains(&day_of(after.wall))
        {
            let day = state.stored.days.entry(day_of(after.wall)).or_default();
            day.add_interval(total, after, &before);
            state.changed();
        }
        state.frame = frame;
    }

    pub(super) fn record_usage(self: &Arc<Self>, generation: u64, id: &str, at: i64, usage: Option<&UserInfo>) {
        if self.file.is_err() || !profile_id(id) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.generation != generation {
            return;
        }
        state.prune(now());
        let providers = &mut state.stored.providers;
        if let Some(reading) = usage.and_then(|u| ProviderSample::from_usage(at, u)) {
            if providers.len() == MAX_PROVIDERS
                && !providers.contains_key(id)
                && let Some(oldest) = providers.iter().min_by_key(|(_, t)| t.latest.at).map(|(id, _)| id.clone())
            {
                providers.remove(&oldest);
            }
            providers
                .entry(id.to_string())
                .and_modify(|t| t.update(reading))
                .or_insert(ProviderTrend {
                    first: reading,
                    latest: reading,
                });
            state.changed();
        } else if providers.remove(id).is_some() {
            state.changed();
        }
        drop(state);
        self.queue_save();
    }

    pub(super) fn forget_provider(self: &Arc<Self>, id: &str) {
        self.record_usage(self.generation(), id, now(), None);
    }

    pub(super) fn prune(self: &Arc<Self>) {
        self.state.lock().unwrap().prune(now());
        self.queue_save();
    }

    fn report(&self, profile: Option<&Profile>, clock: impl FnOnce() -> i64) -> Result<TrafficHistoryReport> {
        self.file()?;
        let mut state = self.state.lock().unwrap();
        let at = clock();
        state.prune(at);
        let days = state.stored.days.iter().map(|(day, traffic)| traffic.report(*day)).collect();
        let estimate = profile.and_then(|p| {
            let exhausted_at = state.stored.providers.get(&p.id)?.exhausted_at(at, p.usage.as_ref()?)?;
            Some(TrafficExhaustionEstimate {
                profile_name: p.name.clone(),
                exhausted_at,
            })
        });
        drop(state);
        self.persist()?;
        Ok(TrafficHistoryReport { days, estimate })
    }

    fn delete(&self) -> Result<()> {
        let file = self.file()?;
        let _disk = self.disk.lock().unwrap();
        file.delete()?;
        let mut state = self.state.lock().unwrap();
        *state = State {
            generation: state.generation.wrapping_add(1),
            saving: state.saving,
            ..Default::default()
        };
        Ok(())
    }

    fn persist(&self) -> Result<()> {
        let file = self.file()?;
        let _disk = self.disk.lock().unwrap();
        let (stored, revision) = {
            let state = self.state.lock().unwrap();
            if !state.dirty {
                return Ok(());
            }
            (state.stored.clone(), state.revision)
        };
        file.save(&stored)?;
        let mut state = self.state.lock().unwrap();
        if state.revision == revision {
            state.dirty = false;
        }
        Ok(())
    }

    fn queue_save(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if self.file.is_err() || !state.dirty || state.saving {
            return;
        }
        state.saving = true;
        drop(state);
        let history = self.clone();
        runtime.spawn_blocking(move || {
            loop {
                let result = history.persist();
                let mut state = history.state.lock().unwrap();
                if let Err(e) = result {
                    tracing::warn!("could not save traffic history: {e}");
                    state.saving = false;
                    return;
                }
                if !state.dirty {
                    state.saving = false;
                    return;
                }
            }
        });
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn clear_temporary(root: &Path) -> io::Result<()> {
    const PREFIX: &str = ".traffic-history.json.";
    let entries = match fs::read_dir(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(PREFIX) && name.ends_with(".tmp") && entry.file_type()?.is_file() {
            remove_if_present(&entry.path())?;
        }
    }
    Ok(())
}

impl Engine {
    /// Daily traffic observed on this device and, when supported, the active plan's estimate.
    pub async fn traffic_history(&self) -> Result<TrafficHistoryReport> {
        let active = self.settings.read().unwrap().active_profile.clone();
        let profile = {
            let profiles = self.profiles.read().unwrap();
            active
                .as_deref()
                .and_then(|id| profiles.get(id))
                .filter(|p| matches!(p.source, Source::Remote { .. }))
                .cloned()
        };
        let history = self.history.clone();
        tokio::task::spawn_blocking(move || history.report(profile.as_ref(), now))
            .await
            .map_err(history_task_error)?
    }

    /// Remove the history file, including provider samples, and invalidate work in flight.
    pub async fn delete_traffic_history(&self) -> Result<()> {
        let history = self.history.clone();
        tokio::task::spawn_blocking(move || history.delete())
            .await
            .map_err(history_task_error)?
    }

    pub(super) fn spawn_history(&self, run_id: u64, api: Mihomo) -> Option<JoinHandle<()>> {
        self.history.file.as_ref().ok()?;
        let me = self.me.clone();
        Some(tokio::spawn(async move {
            loop {
                let Some(engine) = me.upgrade() else { return };
                let generation = engine.history.generation();
                let epoch = engine.stop_epoch();
                drop(engine);
                let sample = tokio::time::timeout(TIMEOUT, api.history_connections())
                    .await
                    .ok()
                    .and_then(Result::ok);
                let Some(engine) = me.upgrade() else { return };
                let wall = now();
                let frame = sample.map(|snapshot| Frame::new(run_id, wall, Instant::now(), snapshot));
                let run = engine.run.lock().await;
                if run.as_ref().is_none_or(|r| r.id != run_id || r.front_kind != CoreKind::Mihomo) {
                    return;
                }
                engine.history.observe(generation, frame.filter(|_| engine.stop_epoch() == epoch));
                drop(run);
                engine.history.queue_save();
                let poll = if engine.quiet.load(std::sync::atomic::Ordering::Relaxed) {
                    QUIET_POLL
                } else {
                    POLL
                };
                drop(engine);
                tokio::time::sleep(poll).await;
            }
        }))
    }
}

fn history_task_error(error: tokio::task::JoinError) -> crate::Error {
    crate::Error::Other(format!("traffic history task failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn open(root: &Path) -> Arc<History> {
        History::open(Some(root.to_path_buf()), root)
    }

    fn snapshot(total: u64, sockets: &[(&str, &str, u64)]) -> HistorySnapshot {
        Mihomo::history_snapshot(&json!({
            "uploadTotal": 0,
            "downloadTotal": total,
            "connections": sockets.iter().map(|(id, process, download)| json!({
                "id": id,
                "metadata": {
                    "process": process,
                    "host": "secret.example",
                    "destinationIP": "203.0.113.42",
                },
                "rule": "secret rule",
                "chains": ["https://proxy.example/secret"],
                "upload": 0,
                "download": download,
                "start": "previous startup",
            })).collect::<Vec<_>>(),
        }))
        .unwrap()
    }


    #[tokio::test]
    async fn a_fresh_engine_reads_aggregates_and_delete_invalidates_in_flight_work() {
        let root = tempfile::tempdir().unwrap();
        let at = day_of(now()) - DAY + 100;
        let tick = Instant::now();
        let bookmark = |seconds, sockets| Frame::new(1, at + seconds, tick + Duration::from_secs(seconds as u64), sockets);
        let first = Engine::new(root.path()).unwrap();
        let generation = first.history.generation();
        let app = r"C:\private-directory\browser.exe";
        let initial = [("private-socket", app, 500)];
        first.history.observe(generation, Some(bookmark(0, snapshot(500, &initial))));
        first.history.observe(
            generation,
            Some(bookmark(10, snapshot(580, &[("private-socket", app, 530), ("other", "", 20)]))),
        );
        first
            .history
            .observe(generation, Some(bookmark(20, snapshot(600, &[("private-socket", app, 545)]))));
        first.traffic_history().await.unwrap();
        drop(first);

        let path = root.path().join(FILE);
        let data = fs::read_to_string(&path).unwrap();
        for secret in ["secret", "private", "203.0.113.42", "previous startup"] {
            assert!(!data.contains(secret), "stored {secret}");
        }
        let second = Engine::new(root.path()).unwrap();
        let report = second.traffic_history().await.unwrap();
        assert_eq!(report.days.len(), 1);
        let day = &report.days[0];
        assert_eq!((day.day, day.upload, day.download), (day_of(at), 0, 100));
        assert_eq!(day.programs[0].name, None);
        assert_eq!(day.programs[0].download, 55);
        assert_eq!(day.programs[1].name.as_deref(), Some("browser.exe"));
        assert_eq!(day.programs[1].download, 45);

        let old_generation = second.history.generation();
        second.history.observe(
            old_generation,
            Some(bookmark(30, snapshot(1_000, &[("private-socket", app, 1_000)]))),
        );
        // Simulate a temporary file left by a process that died in the middle of a save.
        let temporary = crate::store::temp_path(&path);
        fs::copy(&path, &temporary).unwrap();
        // A scheduled write may race the delete, but cannot restore its snapshot after it.
        second.history.queue_save();
        second.delete_traffic_history().await.unwrap();
        assert!(!path.exists() && !temporary.exists());
        second.history.observe(
            old_generation,
            Some(bookmark(40, snapshot(1_500, &[("private-socket", app, 1_500)]))),
        );
        second.history.record_usage(
            old_generation,
            "provider",
            at + 40,
            Some(&UserInfo {
                total: 10_000,
                ..Default::default()
            }),
        );
        let new_generation = second.history.generation();
        second.history.observe(
            new_generation,
            Some(bookmark(50, snapshot(2_000, &[("private-socket", app, 2_000)]))),
        );
        assert!(second.traffic_history().await.unwrap().days.is_empty());
        assert!(!path.exists());
        let clean = open(root.path());
        assert!(clean.report(None, || at + 50).unwrap().days.is_empty());
        second.history.observe(
            new_generation,
            Some(bookmark(60, snapshot(2_010, &[("private-socket", app, 2_010)]))),
        );
        assert_eq!(second.traffic_history().await.unwrap().days[0].download, 10);
    }

    #[tokio::test]
    async fn device_local_storage_ignores_roaming_history_until_explicit_deletion() {
        let roaming = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let roaming_copy = roaming.path().join(FILE);
        let wall = now() - 10;
        let roaming_data = Stored {
            days: BTreeMap::from([(
                day_of(wall),
                Day {
                    unknown: Bytes { upload: 1, download: 2 },
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        fs::write(&roaming_copy, serde_json::to_vec(&roaming_data).unwrap()).unwrap();

        let disabled = Engine::new_with_local_data(roaming.path(), None).unwrap();
        assert!(disabled.traffic_history().await.is_err());
        assert!(roaming_copy.exists());
        drop(disabled);

        let engine = Engine::new_with_local_data(roaming.path(), Some(local.path().to_path_buf())).unwrap();
        assert_eq!(engine.paths.root.as_path(), roaming.path());
        assert!(engine.traffic_history().await.unwrap().days.is_empty());
        assert!(roaming_copy.exists());
        let tick = Instant::now();
        engine.history.observe(0, Some(Frame::new(1, wall, tick, snapshot(100, &[]))));
        engine
            .history
            .observe(0, Some(Frame::new(1, wall + 5, tick + Duration::from_secs(5), snapshot(125, &[]))));
        assert_eq!(engine.traffic_history().await.unwrap().days[0].download, 25);
        let local_copy = local.path().join(FILE);
        assert!(local_copy.exists());
        engine.delete_traffic_history().await.unwrap();
        assert!(!local_copy.exists() && !roaming_copy.exists());
    }

    #[test]
    fn closed_socket_bytes_and_inconsistent_attribution_count_toward_unknown() {
        let root = tempfile::tempdir().unwrap();
        let h = open(root.path());
        let start = day_of(now()) - DAY + 100;
        let tick = Instant::now();
        let before = snapshot(150, &[("kept", "browser", 100), ("closed", "editor", 50)]);
        let mut after = snapshot(200, &[("kept", "browser", 110)]);
        after.upload_total = 15;
        after.connections.as_mut().unwrap().get_mut("kept").unwrap().upload = 5;
        let mut inconsistent = snapshot(210, &[("kept", "browser", 112)]);
        inconsistent.upload_total = 20;
        inconsistent.connections.as_mut().unwrap().get_mut("kept").unwrap().upload = 30;
        for (elapsed, frame) in [(0, before), (10, after), (20, inconsistent)] {
            h.observe(
                0,
                Some(Frame::new(1, start + elapsed, tick + Duration::from_secs(elapsed as u64), frame)),
            );
        }

        let report = h.report(None, || start + 20).unwrap();
        let day = &report.days[0];
        assert_eq!((day.upload, day.download), (20, 60));
        assert_eq!(day.programs.len(), 2);
        let unknown = &day.programs[0];
        assert_eq!((unknown.name.as_deref(), unknown.upload, unknown.download), (None, 15, 48));
        let browser = &day.programs[1];
        assert_eq!(
            (browser.name.as_deref(), browser.upload, browser.download),
            (Some("browser"), 5, 12)
        );
    }

    #[test]
    fn incomplete_socket_sample_preserves_totals_and_defers_attribution() {
        let root = tempfile::tempdir().unwrap();
        let h = open(root.path());
        let start = day_of(now()) - DAY + 100;
        let tick = Instant::now();
        let complete = |upload, download, socket_upload, socket_download| {
            let mut frame = snapshot(download, &[("kept", "browser", socket_download)]);
            frame.upload_total = upload;
            frame.connections.as_mut().unwrap().get_mut("kept").unwrap().upload = socket_upload;
            frame
        };
        let incomplete = Mihomo::history_snapshot(&json!({
            "uploadTotal": 112,
            "downloadTotal": 1_021,
            "connections": [{"id": "kept", "download": 9}],
        }))
        .unwrap();
        for (elapsed, frame) in [
            (0, complete(100, 1_000, 2, 7)),
            (10, incomplete),
            (20, complete(128, 1_048, 6, 13)),
            (30, complete(137, 1_063, 9, 18)),
        ] {
            h.observe(
                0,
                Some(Frame::new(1, start + elapsed, tick + Duration::from_secs(elapsed as u64), frame)),
            );
        }

        let report = h.report(None, || start + 30).unwrap();
        let day = &report.days[0];
        assert_eq!((day.upload, day.download), (37, 63));
        assert_eq!(day.programs.len(), 2);
        let unknown = &day.programs[0];
        assert_eq!((unknown.name.as_deref(), unknown.upload, unknown.download), (None, 34, 58));
        let browser = &day.programs[1];
        assert_eq!((browser.name.as_deref(), browser.upload, browser.download), (Some("browser"), 3, 5));
    }

    #[test]
    fn a_poll_can_update_memory_while_disk_io_is_busy() {
        let root = tempfile::tempdir().unwrap();
        let h = open(root.path());
        let disk = h.disk.lock().unwrap();
        let worker = h.clone();
        let (done, observed) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || {
            let wall = now() - 10;
            let tick = Instant::now();
            worker.observe(0, Some(Frame::new(1, wall, tick, snapshot(10, &[]))));
            worker.observe(0, Some(Frame::new(1, wall + 5, tick + Duration::from_secs(5), snapshot(20, &[]))));
            done.send(()).unwrap();
        });
        let memory_updated = observed.recv_timeout(Duration::from_secs(5));
        drop(disk);
        task.join().unwrap();
        memory_updated.expect("observing a snapshot does not wait on disk");
        assert_eq!(h.report(None, now).unwrap().days[0].download, 10);
    }

    #[test]
    fn reconnects_gaps_counter_resets_and_clock_changes_start_fresh_baselines() {
        let root = tempfile::tempdir().unwrap();
        let h = open(root.path());
        let start = day_of(now()) - DAY + 100;
        let tick = Instant::now();
        let sample = |run, monotonic, wall, total, bytes| {
            h.observe(
                0,
                Some(Frame::new(
                    run,
                    start + wall,
                    tick + Duration::from_secs(monotonic),
                    snapshot(total, &[("id", "curl", bytes)]),
                )),
            );
        };
        sample(1, 0, 0, 100, 100); // first snapshot
        sample(1, 10, 10, 110, 110); // 10
        h.observe(0, None); // controller failure
        sample(1, 30, 30, 300, 300);
        sample(1, 40, 40, 320, 320); // 20
        sample(1, 100, 100, 1_000, 1_000); // sleep or an unobserved gap
        sample(1, 110, 110, 1_025, 1_025); // 25
        sample(2, 120, 120, 2_000, 2_000); // different run, even though its counters are bigger
        sample(2, 130, 130, 2_030, 2_030); // 30
        sample(2, 140, 140, 1, 1); // controller-wide counter reset
        sample(2, 150, 150, 500, 300); // 299
        sample(2, 160, 160, 600, 1); // only this socket's counter reset
        sample(2, 170, 170, 650, 6); // 5
        sample(2, 180, 90, 2_000, 1_000); // wall clock went backwards
        sample(2, 190, 100, 2_010, 1_010); // 10
        sample(2, 200, 400, 3_000, 2_000); // wall clock jumped forwards
        sample(2, 210, 410, 3_011, 2_011); // 11
        let report = h.report(None, || start + 410).unwrap();
        assert_eq!(report.days[0].download, 755);
        assert_eq!(report.days[0].programs[0].name.as_deref(), Some("curl"));
        assert_eq!(report.days[0].programs[0].download, 410);
    }

    #[test]
    fn pruning_uses_thirty_utc_dates_and_removes_expired_data_from_disk() {
        let root = tempfile::tempdir().unwrap();
        let h = open(root.path());
        let midnight = day_of(now());
        {
            let mut state = h.state.lock().unwrap();
            for days_ago in [-1, 0, 29, 30] {
                state.stored.days.insert(midnight - days_ago * DAY, Day::default());
            }
            state.changed();
        }
        h.persist().unwrap();
        let report = h.report(None, || midnight + DAY - 1).unwrap();
        assert_eq!(
            report.days.iter().map(|d| d.day).collect::<Vec<_>>(),
            vec![midnight - 29 * DAY, midnight]
        );
        let stored: Stored = serde_json::from_slice(&fs::read(root.path().join(FILE)).unwrap()).unwrap();
        assert_eq!(stored.days.len(), 2);
        let report = h.report(None, || midnight + 30 * DAY).unwrap();
        assert!(report.days.is_empty());
        assert!(!root.path().join(FILE).exists());
    }

    #[test]
    fn an_estimate_uses_fresh_provider_counters_from_a_single_billing_cycle() {
        let root = tempfile::tempdir().unwrap();
        let last = now();
        let provider = |download| UserInfo {
            upload: 10,
            download,
            total: 1_000,
            expire: Some(last + 14 * DAY),
        };
        let mut profile = Profile {
            id: "plan".into(),
            name: "My plan".into(),
            source: Source::Remote {
                backup_urls: vec![],
                url: "https://provider.example/token".into(),
                user_agent: None,
                update_hours: 12,
                via_proxy: true,
                headers: vec![],
            },
            format: kova_core::subscription::Format::Clash,
            core: Default::default(),
            node_count: 0,
            usage: Some(provider(90)),
            updated_at: last - DAY,
            warnings: vec![],
            support_url: None,
            announce: None,
        };
        let h = open(root.path());
        h.record_usage(0, &profile.id, last - DAY, profile.usage.as_ref());
        assert!(h.report(Some(&profile), || last - DAY).unwrap().estimate.is_none());
        h.record_usage(0, &profile.id, last - DAY + 60, Some(&provider(100)));
        profile.usage = Some(provider(100));
        assert!(h.report(Some(&profile), || last - DAY + 60).unwrap().estimate.is_none());
        h.record_usage(0, &profile.id, last, Some(&provider(190)));
        profile.usage = Some(provider(190));
        // A poll captured just before the latest provider reading can arrive after it.
        h.observe(0, Some(Frame::new(1, last - 1, Instant::now(), snapshot(100, &[]))));
        h.persist().unwrap();
        drop(h);

        let h = open(root.path());
        let estimate = h.report(Some(&profile), || last).unwrap().estimate.unwrap();
        assert_eq!((estimate.profile_name, estimate.exhausted_at), ("My plan".into(), last + 8 * DAY));
        assert!(h.report(Some(&profile), || last + 3 * DAY).unwrap().estimate.is_none());
        // A provider can reset a single counter even while total consumption goes up.
        profile.usage = Some(UserInfo {
            upload: 0,
            ..provider(290)
        });
        h.record_usage(0, &profile.id, last + 3 * DAY, profile.usage.as_ref());
        assert!(h.report(Some(&profile), || last + 3 * DAY).unwrap().estimate.is_none());
        h.record_usage(0, &profile.id, last + 4 * DAY, None);
        assert!(h.report(Some(&profile), || last + 4 * DAY).unwrap().estimate.is_none());
        assert!(!root.path().join(FILE).exists());
    }
}
