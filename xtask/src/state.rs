//! App state that lives in the `apps` runtime directory and reaches the SD card only at checkpoints.

use anyhow::{Context, Result, bail, ensure};
use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

mod units;
pub(crate) use units::check;

const PODMAN: &str = "/usr/bin/podman";
const SYSTEMCTL: &str = "/usr/bin/systemctl";
/// ntfy's loopback listener from `apps/monitoring/ntfy.container`.
const TOPIC: &str = "http://127.0.0.1:8081/home-status";
/// The publisher that already sends Beszel's monitoring alerts.
const PUBLISHER: &str = "beszel";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum App {
    Beszel,
    Humidity,
}

impl App {
    pub(crate) const ALL: [Self; 2] = [Self::Beszel, Self::Humidity];

    pub(crate) fn parse(name: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|app| app.name() == name)
            .context("unknown app state; expected monitoring-beszel or humidity-monitor")
    }

    /// The app's systemd unit name without its `.service` suffix.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Beszel => "monitoring-beszel",
            Self::Humidity => "humidity-monitor",
        }
    }

    /// The data directory inside the app's container.
    fn data(self) -> &'static str {
        match self {
            Self::Beszel => "/beszel_data",
            Self::Humidity => "/data",
        }
    }

    /// Where the app kept its data before its state moved to memory.
    fn legacy(self, home: &Path) -> PathBuf {
        match self {
            Self::Beszel => {
                home.join(".local/share/containers/storage/volumes/monitoring-beszel/_data")
            }
            Self::Humidity => home.join("humidity-monitor"),
        }
    }
}

/// Snapshot generations on the SD card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Generation {
    /// A copy in progress, never restored.
    Incoming,
    /// A complete copy that is newer than `Current` and waits for rotation.
    Staged,
    Current,
    Previous,
}

impl Generation {
    fn name(self) -> &'static str {
        match self {
            Self::Incoming => "incoming",
            Self::Staged => "staged",
            Self::Current => "current",
            Self::Previous => "previous",
        }
    }
}

/// Where one app's state lives in memory and on the SD card.
struct Places {
    memory: PathBuf,
    partial: PathBuf,
    /// A released memory copy, moved aside so a partial removal is never restored.
    discard: PathBuf,
    lock: PathBuf,
    snapshots: PathBuf,
    /// Present on the SD card while the newest memory copy hasn't reached it.
    unsaved: PathBuf,
    legacy: PathBuf,
}

impl Places {
    fn new(app: App, runtime: &Path, home: &Path) -> Self {
        let root = runtime.join("state");
        let card = home.join("state");
        Self {
            memory: root.join(app.name()),
            partial: root.join(format!(".{}.partial", app.name())),
            discard: root.join(format!(".{}.discard", app.name())),
            lock: root.join(format!(".{}.lock", app.name())),
            snapshots: card.join(app.name()),
            unsaved: card.join(format!(".{}.unsaved", app.name())),
            legacy: app.legacy(home),
        }
    }

    fn generation(&self, generation: Generation) -> PathBuf {
        self.snapshots.join(generation.name())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    Memory,
    Snapshot(Generation),
    Legacy,
}

#[derive(Clone, Copy, Debug, Default)]
struct Found {
    memory: bool,
    staged: bool,
    current: bool,
    previous: bool,
    legacy: bool,
}

impl Found {
    fn inspect(places: &Places) -> Result<Self> {
        Ok(Self {
            memory: directory(&places.memory)?,
            staged: directory(&places.generation(Generation::Staged))?,
            current: directory(&places.generation(Generation::Current))?,
            previous: directory(&places.generation(Generation::Previous))?,
            legacy: directory(&places.legacy)?,
        })
    }

    fn snapshot(self) -> bool {
        self.staged || self.current || self.previous
    }
}

/// The copy a restore uses.
/// Memory outlives a failed save, a staged snapshot is newer than the current one, and legacy data only seeds the first start.
fn origin(found: Found) -> Option<Origin> {
    if found.memory {
        Some(Origin::Memory)
    } else if found.staged {
        Some(Origin::Snapshot(Generation::Staged))
    } else if found.current {
        Some(Origin::Snapshot(Generation::Current))
    } else if found.previous {
        Some(Origin::Snapshot(Generation::Previous))
    } else if found.legacy {
        Some(Origin::Legacy)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Initialized {
    Created,
    Kept,
}

/// Whether `path` is a directory, refusing any other file type in its place.
fn directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(metadata.is_dir(), "{} is not a directory", path.display());
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| path.display().to_string()),
    }
}

fn private_directories(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("create {}", path.display()))
}

fn remove_tree(path: &Path) -> Result<()> {
    if directory(path)? {
        fs::remove_dir_all(path).with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("sync {}", path.display()))
}

/// Holds the app's state lock, waiting while another restore or save runs.
fn lock(places: &Places) -> Result<crate::OperationLock> {
    private_directories(places.lock.parent().context("lock has no parent")?)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&places.lock)?;
    crate::OperationLock::wait(file)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Durability {
    /// The runtime directory, which a power loss erases anyway.
    Memory,
    /// The SD card, where every file and directory reaches the device before the copy counts.
    Card,
}

/// Copies a directory tree with its modes, owners, and symbolic links into a path that must not exist.
fn copy_tree(source: &Path, destination: &Path, durability: Durability) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    let kind = metadata.file_type();
    if kind.is_dir() {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(destination)
            .with_context(|| format!("create {}", destination.display()))?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(
                &entry.path(),
                &destination.join(entry.file_name()),
                durability,
            )?;
        }
        std::os::unix::fs::lchown(destination, Some(metadata.uid()), Some(metadata.gid()))?;
        fs::set_permissions(destination, metadata.permissions())?;
        if durability == Durability::Card {
            sync_directory(destination)?;
        }
    } else if kind.is_file() {
        let mut input = fs::File::open(source)?;
        let mut output = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(destination)
            .with_context(|| format!("create {}", destination.display()))?;
        io::copy(&mut input, &mut output)?;
        output.flush()?;
        std::os::unix::fs::lchown(destination, Some(metadata.uid()), Some(metadata.gid()))?;
        output.set_permissions(metadata.permissions())?;
        if durability == Durability::Card {
            output.sync_all()?;
        }
    } else if kind.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(source)?, destination)?;
        std::os::unix::fs::lchown(destination, Some(metadata.uid()), Some(metadata.gid()))?;
    } else if kind.is_socket() {
        println!(
            "Skipped socket {}, which a restarted app creates again",
            source.display()
        );
    } else {
        bail!(
            "{} is not a file, directory, symbolic link, or socket",
            source.display()
        );
    }
    Ok(())
}

/// An entry's path, inode, size, and modification and change times, which any write alters.
type Entry = (PathBuf, u64, u64, [i64; 4]);

fn manifest(root: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        }
        entries.push((
            path,
            metadata.ino(),
            metadata.size(),
            [
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ],
        ));
    }
    entries.sort();
    Ok(entries)
}

/// Copies `source` and refuses the copy when anything under it changed meanwhile.
/// A process that starts during a checkpoint would otherwise leave a copy mixed from two moments.
fn copy_unchanged(
    source: &Path,
    destination: &Path,
    durability: Durability,
    meanwhile: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let before = manifest(source)?;
    copy_tree(source, destination, durability)?;
    meanwhile()?;
    ensure!(
        manifest(source)? == before,
        "{} changed during the copy; keep its app stopped while saving",
        source.display()
    );
    Ok(())
}

fn empty(path: &Path) -> Result<bool> {
    Ok(fs::read_dir(path)?.next().is_none())
}

/// Moves a complete staged snapshot to current and keeps the replaced one as previous.
/// Every intermediate state leaves a complete staged or current snapshot.
fn promote(places: &Places) -> Result<()> {
    let staged = places.generation(Generation::Staged);
    if !directory(&staged)? {
        return Ok(());
    }
    let current = places.generation(Generation::Current);
    if directory(&current)? {
        remove_tree(&places.generation(Generation::Previous))?;
        fs::rename(&current, places.generation(Generation::Previous))?;
    }
    fs::rename(&staged, &current)?;
    sync_directory(&places.snapshots)
}

fn restore(places: &Places) -> Result<Origin> {
    let _lock = lock(places)?;
    remove_tree(&places.discard)?;
    let found = Found::inspect(places)?;
    let origin = origin(found).context(
        "no snapshot or earlier data exists; run state-init only for an app that has never stored data",
    )?;
    let source = match origin {
        Origin::Memory => return Ok(origin),
        Origin::Snapshot(generation) => places.generation(generation),
        Origin::Legacy => places.legacy.clone(),
    };
    remove_tree(&places.partial)?;
    copy_tree(&source, &places.partial, Durability::Memory)?;
    fs::rename(&places.partial, &places.memory)?;
    Ok(origin)
}

fn save(places: &Places) -> Result<()> {
    let _lock = lock(places)?;
    save_locked(places)
}

fn save_locked(places: &Places) -> Result<()> {
    ensure!(
        directory(&places.memory)?,
        "no state in memory to save; start the app's state unit first"
    );
    private_directories(&places.snapshots)?;
    let card = places
        .snapshots
        .parent()
        .context("snapshots have no parent")?;
    // The mark outlives a save that fails or that a shutdown ends, so the next restore can report it.
    fs::write(&places.unsaved, "")?;
    sync_directory(card)?;
    promote(places)?;
    let current = places.generation(Generation::Current);
    ensure!(
        !empty(&places.memory)? || !directory(&current)? || empty(&current)?,
        "refusing to replace a snapshot that holds data with an empty memory copy"
    );
    let incoming = places.generation(Generation::Incoming);
    remove_tree(&incoming)?;
    copy_unchanged(&places.memory, &incoming, Durability::Card, || Ok(()))?;
    sync_directory(&places.snapshots)?;
    fs::rename(&incoming, places.generation(Generation::Staged))?;
    sync_directory(&places.snapshots)?;
    promote(places)?;
    fs::remove_file(&places.unsaved)?;
    sync_directory(card)
}

/// Saves the state and releases its memory copy, which stays in place when the save fails.
fn unload(places: &Places) -> Result<()> {
    let _lock = lock(places)?;
    save_locked(places)?;
    remove_tree(&places.discard)?;
    fs::rename(&places.memory, &places.discard)?;
    remove_tree(&places.discard)
}

fn initialize(places: &Places) -> Result<Initialized> {
    let _lock = lock(places)?;
    let found = Found::inspect(places)?;
    if found.snapshot() || found.legacy {
        return Ok(Initialized::Kept);
    }
    private_directories(&places.generation(Generation::Current))?;
    sync_directory(&places.snapshots)?;
    sync_directory(
        places
            .snapshots
            .parent()
            .context("snapshots have no parent")?,
    )?;
    Ok(Initialized::Created)
}

/// Whether systemd reports the app as stopped, so its files are quiescent.
fn app_stopped(state: &str) -> bool {
    matches!(state.trim(), "inactive" | "failed")
}

/// The Beszel publisher's token from ntfy's provisioning environment.
fn publisher_token(environment: &str) -> Result<&str> {
    environment
        .lines()
        .find_map(|line| line.strip_prefix("NTFY_AUTH_TOKENS="))
        .context("ntfy declares no access tokens")?
        .split(',')
        .find_map(|entry| {
            let mut fields = entry.split(':');
            (fields.next() == Some(PUBLISHER)).then(|| fields.next())?
        })
        .filter(|token| !token.is_empty())
        .context("ntfy declares no token for the Beszel publisher")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Restore,
    Save,
    Unload,
    Initialize,
}

impl Operation {
    pub(crate) fn parse(command: &str) -> Option<Self> {
        Some(match command {
            "state-restore" => Self::Restore,
            "state-save" => Self::Save,
            "state-unload" => Self::Unload,
            "state-init" => Self::Initialize,
            _ => return None,
        })
    }

    fn command(self) -> &'static str {
        match self {
            Self::Restore => "state-restore",
            Self::Save => "state-save",
            Self::Unload => "state-unload",
            Self::Initialize => "state-init",
        }
    }
}

fn environment_path(name: &str) -> Result<PathBuf> {
    let path = PathBuf::from(env::var_os(name).with_context(|| format!("{name} is not set"))?);
    ensure!(path.is_absolute(), "{name} must be an absolute path");
    Ok(path)
}

/// Runs a state operation for the `apps` account.
/// File work runs inside `podman unshare`, because container users own Beszel's files.
pub(crate) fn run(operation: Operation, app: &str) -> Result<()> {
    let app = App::parse(app)?;
    let runtime = environment_path("XDG_RUNTIME_DIR")?;
    let home = environment_path("HOME")?;
    if matches!(operation, Operation::Save | Operation::Unload) {
        let unit = format!("{}.service", app.name());
        let state = Command::new(SYSTEMCTL)
            .args(["--user", "show", "--property=ActiveState", "--value", &unit])
            .output()?;
        ensure!(state.status.success(), "could not read the state of {unit}");
        ensure!(
            app_stopped(&String::from_utf8(state.stdout)?),
            "stop {unit} before saving its state"
        );
    }
    let status = Command::new(PODMAN)
        .arg("unshare")
        .arg(env::current_exe()?)
        .args(["state-files", operation.command(), app.name()])
        .arg(&runtime)
        .arg(&home)
        .status()?;
    ensure!(
        status.success(),
        "{} for {} failed with {status}",
        operation.command(),
        app.name()
    );
    // A save that failed during shutdown couldn't report itself, because the user manager was stopping.
    if operation == Operation::Restore && Places::new(app, &runtime, &home).unsaved.exists() {
        println!(
            "The last {} save didn't finish, so the restored state can be older",
            app.name()
        );
        let report = format!("app-state-alert@{}.service", app.name());
        // The restored state is complete, so a warning that can't be queued mustn't keep the app down.
        match Command::new(SYSTEMCTL)
            .args(["--user", "start", "--no-block", &report])
            .status()
        {
            Ok(status) if status.success() => {}
            outcome => eprintln!("Could not queue {report}: {outcome:?}"),
        }
    }
    Ok(())
}

/// The file work of `run`, given explicit runtime and home directories.
pub(crate) fn files(command: &str, app: &str, runtime: &Path, home: &Path) -> Result<()> {
    let operation = Operation::parse(command).context("unknown state operation")?;
    let app = App::parse(app)?;
    ensure!(
        runtime.is_absolute() && home.is_absolute(),
        "state directories must be absolute paths"
    );
    let places = Places::new(app, runtime, home);
    let name = app.name();
    match operation {
        Operation::Restore => match restore(&places)? {
            Origin::Memory => println!("Kept the {name} state that is already in memory"),
            Origin::Snapshot(generation) => println!(
                "Restored {name} state from its {} snapshot",
                generation.name()
            ),
            Origin::Legacy => println!(
                "Copied {name} data from {} into memory and left the original unchanged",
                places.legacy.display()
            ),
        },
        Operation::Save => {
            save(&places)?;
            println!("Saved {name} state to {}", places.snapshots.display());
        }
        Operation::Unload => {
            unload(&places)?;
            println!(
                "Saved {name} state to {} and released its memory copy",
                places.snapshots.display()
            );
        }
        Operation::Initialize => match initialize(&places)? {
            Initialized::Created => println!("Created an empty {name} snapshot"),
            Initialized::Kept => println!("Kept existing {name} data; nothing to initialize"),
        },
    }
    Ok(())
}

/// Reports a failed restore or save through the private ntfy topic.
/// Repeats an attempt until it succeeds or the next one would start after the deadline.
fn persist<T>(
    deadline: Instant,
    pause: Duration,
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    loop {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) if Instant::now() + pause < deadline => {
                eprintln!("Retrying after {error:#}");
                thread::sleep(pause);
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn alert(app: &str) -> Result<()> {
    let app = App::parse(app)?;
    let environment =
        fs::read_to_string(environment_path("HOME")?.join(".config/monitoring/ntfy.env"))
            .context("read the ntfy environment")?;
    let token = publisher_token(&environment)?;
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;
    // At boot ntfy's container can report active before it listens, and the unit allows one minute.
    persist(
        Instant::now() + Duration::from_secs(45),
        Duration::from_secs(3),
        || {
            client
                .post(TOPIC)
                .bearer_auth(token)
                .header("Title", format!("{} state not saved or restored", app.name()))
                .header("Priority", "high")
                .header("Tags", "warning")
                .body(format!(
                    "The Pi failed to save or restore {} state. Read the app-state@{0} and app-state-checkpoint@{0} journals.",
                    app.name()
                ))
                .send()?
                .error_for_status()?;
            Ok(())
        },
    )?;
    println!("Reported the failed {} state operation", app.name());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        App, Durability, Found, Generation, Initialized, Origin, Places, app_stopped,
        copy_unchanged, initialize, origin, persist, publisher_token, restore, save, unload,
    };
    use anyhow::{Context, Result};
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };

    /// A private temporary directory that is removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Result<Self> {
            let mut nonce = [0_u8; 8];
            getrandom::fill(&mut nonce)
                .map_err(|error| anyhow::anyhow!("scratch identity: {error}"))?;
            // A short root keeps socket paths within the Unix socket address limit.
            let path = Path::new("/tmp").join(format!(
                "pi-state-{}",
                nonce
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            ));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }

        fn places(&self, app: App) -> Places {
            Places::new(app, &self.0.join("run"), &self.0.join("home"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = make_writable(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_writable(path: &Path) -> Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.is_dir() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            for entry in fs::read_dir(path)? {
                make_writable(&entry?.path())?;
            }
        }
        Ok(())
    }

    /// Writes `files` as `(relative path, content)` under `root`, creating parents.
    fn populate(root: &Path, files: &[(&str, &str)]) -> Result<()> {
        fs::create_dir_all(root)?;
        for (name, content) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().context("fixture path has no parent")?)?;
            fs::write(path, content)?;
        }
        Ok(())
    }

    fn read(root: &Path, name: &str) -> Result<String> {
        Ok(fs::read_to_string(root.join(name))?)
    }

    #[test]
    fn accepts_only_the_apps_whose_state_lives_in_memory() -> Result<()> {
        for app in App::ALL {
            assert_eq!(App::parse(app.name())?, app);
        }
        for name in ["monitoring-ntfy", "excalidraw", "../monitoring-beszel", ""] {
            assert!(App::parse(name).is_err(), "accepted {name:?}");
        }
        Ok(())
    }

    #[test]
    fn restores_from_memory_then_staged_current_previous_and_legacy_data() {
        for bits in 0_u8..32 {
            let found = Found {
                memory: bits & 1 != 0,
                staged: bits & 2 != 0,
                current: bits & 4 != 0,
                previous: bits & 8 != 0,
                legacy: bits & 16 != 0,
            };
            let expected = if found.memory {
                Some(Origin::Memory)
            } else if found.staged {
                Some(Origin::Snapshot(Generation::Staged))
            } else if found.current {
                Some(Origin::Snapshot(Generation::Current))
            } else if found.previous {
                Some(Origin::Snapshot(Generation::Previous))
            } else if found.legacy {
                Some(Origin::Legacy)
            } else {
                None
            };
            assert_eq!(origin(found), expected, "{found:?}");
        }
    }

    #[test]
    fn restore_copies_the_current_snapshot_with_modes_and_links() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        let current = places.generation(Generation::Current);
        populate(&current, &[("data.db", "rows"), ("nested/key", "secret")])?;
        fs::set_permissions(
            current.join("nested/key"),
            fs::Permissions::from_mode(0o600),
        )?;
        symlink("data.db", current.join("link"))?;
        assert_eq!(restore(&places)?, Origin::Snapshot(Generation::Current));
        assert_eq!(read(&places.memory, "data.db")?, "rows");
        assert_eq!(read(&places.memory, "nested/key")?, "secret");
        assert_eq!(
            fs::metadata(places.memory.join("nested/key"))?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_link(places.memory.join("link"))?,
            Path::new("data.db")
        );
        assert!(!places.partial.exists());
        Ok(())
    }

    #[test]
    fn restore_keeps_a_memory_copy_that_a_failed_save_left_behind() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        populate(
            &places.generation(Generation::Current),
            &[("data.db", "old")],
        )?;
        populate(&places.memory, &[("data.db", "newer")])?;
        assert_eq!(restore(&places)?, Origin::Memory);
        assert_eq!(read(&places.memory, "data.db")?, "newer");
        Ok(())
    }

    #[test]
    fn restore_discards_an_interrupted_restore() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Humidity);
        populate(
            &places.generation(Generation::Current),
            &[("readings.redb", "kept")],
        )?;
        populate(
            &places.partial,
            &[("readings.redb", "torn"), ("extra", "torn")],
        )?;
        restore(&places)?;
        assert_eq!(read(&places.memory, "readings.redb")?, "kept");
        assert!(!places.memory.join("extra").exists());
        assert!(!places.partial.exists());
        Ok(())
    }

    #[test]
    fn restore_prefers_a_staged_snapshot_and_falls_back_to_the_previous_one() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Humidity);
        populate(
            &places.generation(Generation::Previous),
            &[("readings.redb", "previous")],
        )?;
        populate(
            &places.generation(Generation::Staged),
            &[("readings.redb", "staged")],
        )?;
        assert_eq!(restore(&places)?, Origin::Snapshot(Generation::Staged));
        assert_eq!(read(&places.memory, "readings.redb")?, "staged");
        fs::remove_dir_all(&places.memory)?;
        fs::remove_dir_all(places.generation(Generation::Staged))?;
        assert_eq!(restore(&places)?, Origin::Snapshot(Generation::Previous));
        assert_eq!(read(&places.memory, "readings.redb")?, "previous");
        Ok(())
    }

    #[test]
    fn the_first_restore_copies_legacy_data_without_changing_it() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Humidity);
        assert_eq!(places.legacy, scratch.0.join("home/humidity-monitor"));
        populate(&places.legacy, &[("readings.redb", "history")])?;
        assert_eq!(restore(&places)?, Origin::Legacy);
        assert_eq!(read(&places.memory, "readings.redb")?, "history");
        assert_eq!(read(&places.legacy, "readings.redb")?, "history");
        fs::write(places.memory.join("readings.redb"), "changed")?;
        save(&places)?;
        assert_eq!(read(&places.legacy, "readings.redb")?, "history");
        Ok(())
    }

    #[test]
    fn restore_refuses_an_app_without_a_snapshot_or_legacy_data() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        assert_eq!(
            places.legacy,
            scratch
                .0
                .join("home/.local/share/containers/storage/volumes/monitoring-beszel/_data")
        );
        assert!(restore(&places).is_err());
        assert!(!places.memory.exists());
        populate(
            &places.generation(Generation::Incoming),
            &[("data.db", "torn")],
        )?;
        assert!(restore(&places).is_err(), "restored an incomplete copy");
        assert!(!places.memory.exists());
        Ok(())
    }

    #[test]
    fn save_keeps_the_newest_copy_and_one_previous_generation() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        populate(&places.memory, &[("data.db", "first")])?;
        save(&places)?;
        assert_eq!(
            read(&places.generation(Generation::Current), "data.db")?,
            "first"
        );
        assert!(!places.generation(Generation::Previous).exists());
        fs::write(places.memory.join("data.db"), "second")?;
        save(&places)?;
        fs::write(places.memory.join("data.db"), "third")?;
        save(&places)?;
        assert_eq!(
            read(&places.generation(Generation::Current), "data.db")?,
            "third"
        );
        assert_eq!(
            read(&places.generation(Generation::Previous), "data.db")?,
            "second"
        );
        let mut generations: Vec<_> = fs::read_dir(&places.snapshots)?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<Result<_>>()?;
        generations.sort();
        assert_eq!(generations, ["current", "previous"]);
        assert_eq!(read(&places.memory, "data.db")?, "third");
        Ok(())
    }

    #[test]
    fn save_replaces_files_that_the_app_deleted() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        populate(
            &places.memory,
            &[("data.db", "rows"), ("data.db-wal", "log")],
        )?;
        save(&places)?;
        fs::remove_file(places.memory.join("data.db-wal"))?;
        save(&places)?;
        assert!(
            !places
                .generation(Generation::Current)
                .join("data.db-wal")
                .exists()
        );
        Ok(())
    }

    #[test]
    fn save_discards_an_interrupted_copy_and_finishes_an_interrupted_rotation() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        populate(
            &places.generation(Generation::Previous),
            &[("data.db", "oldest")],
        )?;
        populate(
            &places.generation(Generation::Staged),
            &[("data.db", "staged")],
        )?;
        populate(
            &places.generation(Generation::Incoming),
            &[("data.db", "torn"), ("junk", "torn")],
        )?;
        populate(&places.memory, &[("data.db", "memory")])?;
        save(&places)?;
        assert_eq!(
            read(&places.generation(Generation::Current), "data.db")?,
            "memory"
        );
        assert!(!places.generation(Generation::Current).join("junk").exists());
        assert_eq!(
            read(&places.generation(Generation::Previous), "data.db")?,
            "staged"
        );
        assert!(!places.generation(Generation::Staged).exists());
        assert!(!places.generation(Generation::Incoming).exists());
        Ok(())
    }

    #[test]
    fn save_refuses_to_replace_a_snapshot_without_a_memory_copy() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        populate(
            &places.generation(Generation::Current),
            &[("data.db", "kept")],
        )?;
        populate(
            &places.generation(Generation::Previous),
            &[("data.db", "older")],
        )?;
        assert!(save(&places).is_err());
        fs::create_dir_all(&places.memory)?;
        assert!(
            save(&places).is_err(),
            "replaced a snapshot with an empty copy"
        );
        assert_eq!(
            read(&places.generation(Generation::Current), "data.db")?,
            "kept"
        );
        assert_eq!(
            read(&places.generation(Generation::Previous), "data.db")?,
            "older"
        );
        Ok(())
    }

    #[test]
    fn save_keeps_an_empty_state_that_was_initialized_empty() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        assert_eq!(initialize(&places)?, Initialized::Created);
        restore(&places)?;
        save(&places)?;
        assert_eq!(
            fs::read_dir(places.generation(Generation::Current))?.count(),
            0
        );
        Ok(())
    }

    #[test]
    fn save_skips_sockets_and_refuses_other_special_files() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        populate(&places.memory, &[("data.db", "rows")])?;
        let _listener = std::os::unix::net::UnixListener::bind(places.memory.join("notify"))?;
        save(&places)?;
        assert!(
            !places
                .generation(Generation::Current)
                .join("notify")
                .exists()
        );
        let status = std::process::Command::new("mkfifo")
            .arg(places.memory.join("pipe"))
            .status()?;
        assert!(status.success());
        assert!(save(&places).is_err());
        assert_eq!(
            read(&places.generation(Generation::Current), "data.db")?,
            "rows"
        );
        Ok(())
    }

    #[test]
    fn unload_saves_and_releases_memory_but_keeps_it_when_the_save_fails() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Humidity);
        populate(&places.memory, &[("readings.redb", "history")])?;
        unload(&places)?;
        assert!(!places.memory.exists());
        assert_eq!(
            read(&places.generation(Generation::Current), "readings.redb")?,
            "history"
        );
        restore(&places)?;
        fs::write(places.memory.join("readings.redb"), "newer")?;
        fs::set_permissions(&places.snapshots, fs::Permissions::from_mode(0o500))?;
        let result = unload(&places);
        fs::set_permissions(&places.snapshots, fs::Permissions::from_mode(0o700))?;
        assert!(result.is_err());
        assert_eq!(read(&places.memory, "readings.redb")?, "newer");
        assert_eq!(restore(&places)?, Origin::Memory);
        Ok(())
    }

    #[test]
    fn a_partly_released_memory_copy_is_never_restored() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        populate(&places.memory, &[("data.db", "saved"), ("key", "secret")])?;
        unload(&places)?;
        assert!(!places.memory.exists() && !places.discard.exists());
        // A stop timeout can end the release after the move and before the removal finishes.
        populate(&places.discard, &[("key", "secret")])?;
        assert_eq!(restore(&places)?, Origin::Snapshot(Generation::Current));
        assert_eq!(read(&places.memory, "data.db")?, "saved");
        assert!(!places.discard.exists());
        Ok(())
    }

    #[test]
    fn a_copy_fails_when_the_app_writes_to_its_state_meanwhile() -> Result<()> {
        let scratch = Scratch::new()?;
        let source = scratch.0.join("source");
        populate(&source, &[("data.db", "rows")])?;
        copy_unchanged(
            &source,
            &scratch.0.join("quiet"),
            Durability::Memory,
            || Ok(()),
        )?;
        for (name, write) in [
            ("same-size", ("data.db", "rowz")),
            ("new-file", ("data.db-wal", "page")),
        ] {
            let result = copy_unchanged(&source, &scratch.0.join(name), Durability::Memory, || {
                Ok(fs::write(source.join(write.0), write.1)?)
            });
            assert!(result.is_err(), "accepted a copy despite {name}");
        }
        Ok(())
    }

    #[test]
    fn an_unfinished_save_stays_marked_until_a_later_save_succeeds() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Humidity);
        populate(&places.memory, &[("readings.redb", "history")])?;
        save(&places)?;
        assert!(!places.unsaved.exists());
        fs::set_permissions(&places.snapshots, fs::Permissions::from_mode(0o500))?;
        let result = unload(&places);
        fs::set_permissions(&places.snapshots, fs::Permissions::from_mode(0o700))?;
        assert!(result.is_err());
        assert!(places.unsaved.is_file());
        unload(&places)?;
        assert!(!places.unsaved.exists());
        Ok(())
    }

    #[test]
    fn initialization_creates_an_empty_snapshot_only_for_an_app_without_data() -> Result<()> {
        let scratch = Scratch::new()?;
        let places = scratch.places(App::Beszel);
        assert_eq!(initialize(&places)?, Initialized::Created);
        assert_eq!(
            fs::read_dir(places.generation(Generation::Current))?.count(),
            0
        );
        assert_eq!(initialize(&places)?, Initialized::Kept);

        let legacy = Scratch::new()?;
        let places = legacy.places(App::Humidity);
        populate(&places.legacy, &[("readings.redb", "history")])?;
        assert_eq!(initialize(&places)?, Initialized::Kept);
        assert!(!places.snapshots.exists());

        let previous = Scratch::new()?;
        let places = previous.places(App::Humidity);
        populate(
            &places.generation(Generation::Previous),
            &[("readings.redb", "older")],
        )?;
        assert_eq!(initialize(&places)?, Initialized::Kept);
        assert!(!places.generation(Generation::Current).exists());
        Ok(())
    }

    #[test]
    fn saves_only_an_app_that_systemd_reports_stopped() {
        for state in ["inactive\n", "failed"] {
            assert!(app_stopped(state), "{state}");
        }
        for state in ["active", "activating", "deactivating", "reloading", ""] {
            assert!(!app_stopped(state), "{state}");
        }
    }

    #[test]
    fn reads_the_beszel_publisher_token_from_the_ntfy_environment() -> Result<()> {
        let environment = "NTFY_BASE_URL=https://ntfy.example.ts.net\nNTFY_AUTH_USERS=beszel:hash:user\nNTFY_AUTH_TOKENS=humidity-publisher:tk_other:Humidity,beszel:tk_synthetic:Beszel\n";
        assert_eq!(publisher_token(environment)?, "tk_synthetic");
        for invalid in [
            "NTFY_AUTH_TOKENS=humidity-publisher:tk_other:Humidity\n",
            "NTFY_AUTH_TOKENS=beszel::Beszel\n",
            "NTFY_AUTH_USERS=beszel:tk_synthetic:user\n",
            "",
        ] {
            assert!(publisher_token(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn an_alert_retries_until_ntfy_listens_and_keeps_the_last_error_at_the_deadline() {
        let pause = Duration::ZERO;
        let mut calls = 0;
        let result = persist(Instant::now() + Duration::from_secs(5), pause, || {
            calls += 1;
            if calls < 3 {
                anyhow::bail!("connection refused {calls}")
            }
            Ok(calls)
        });
        assert_eq!(result.ok(), Some(3));
        let mut calls = 0;
        let error = persist(Instant::now(), pause, || -> Result<()> {
            calls += 1;
            anyhow::bail!("connection refused {calls}")
        })
        .expect_err("a passed deadline must end the retries");
        assert_eq!(calls, 1);
        assert_eq!(error.to_string(), "connection refused 1");
    }
}
