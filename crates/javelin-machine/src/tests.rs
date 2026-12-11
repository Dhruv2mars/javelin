//! Scenario tests across modules: create, materialize, kill and recover, spares, base swaps,
//! the budget across processes and the pressure order.
//!
//! Kill tests run this same test binary as a child process (`child_entry`), which kills
//! itself with SIGKILL at a named step, then the parent runs recovery and checks the result.

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};

use javelin_model::{ContentId, ErrorCode, LayerId, Mode, RepoPath};

use crate::{
    Change, ChargeKind, CreateOptions, Error, LayerState, LimitKind, Machine, MemoryContent,
    Pressure, Repo, RepoName, Request, Result, Scope, Slots, StaleRule, Tier, Trash, layer_key,
};
#[cfg(unix)]
use crate::{LimitsFile, create::Step};

/// A trash queue that drains at once: it renames the item into the trash folder, deletes
/// it, and releases its charge, as the real drainer eventually does. It also records every
/// pressure step it is asked to run.
#[derive(Clone)]
struct Drain {
    machine: Machine,
    calls: Arc<Mutex<Vec<String>>>,
    /// Entries each pressure step frees, by releasing the charges it names.
    frees: Arc<Mutex<BTreeMap<&'static str, Vec<String>>>>,
}

impl Drain {
    fn new(machine: &Machine) -> Self {
        Self {
            machine: machine.clone(),
            calls: Arc::default(),
            frees: Arc::default(),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn step(&mut self, name: &'static str) -> Result<()> {
        self.calls.lock().unwrap().push(name.into());
        let keys = self.frees.lock().unwrap().remove(name).unwrap_or_default();
        for key in keys {
            self.machine.budget().uncharge(&key)?;
        }
        Ok(())
    }
}

impl Trash for Drain {
    fn trash(&mut self, path: &Path, charge: Option<&str>) -> Result<()> {
        self.calls.lock().unwrap().push("trash".into());
        let item = self
            .machine
            .layout()
            .trash_items_dir()
            .join(LayerId::generate()?.to_string());
        fs::rename(path, &item)?;
        if item.is_dir() {
            fs::remove_dir_all(&item)?;
        } else {
            fs::remove_file(&item)?;
        }
        if let Some(key) = charge {
            self.machine.budget().uncharge(key)?;
        }
        Ok(())
    }
}

impl Pressure for Drain {
    fn evict_unlinked_trees(&mut self, _: u64) -> Result<()> {
        self.step("evict")
    }
    fn drop_warm_folders(&mut self, _: u64) -> Result<()> {
        self.step("warm")
    }
    fn hibernate_least_recent(&mut self, _: u64) -> Result<()> {
        self.step("hibernate")
    }
    fn wait_for_trash(&mut self, _: u64) -> Result<()> {
        self.step("wait_for_trash")
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    machine: Machine,
    repo: Repo,
    content: MemoryContent,
    /// Path to content ID of the current base.
    files: BTreeMap<String, ContentId>,
}

const FILES: usize = 120;

fn base_changes(version: u64, content: &mut MemoryContent) -> Vec<Change> {
    let mut changes: Vec<Change> = (0..FILES)
        .map(|i| {
            let path = format!("pkg{}/src/m{}/file{i}.rs", i % 5, i % 3);
            Change::Put {
                path: RepoPath::parse(&path).unwrap(),
                content: content.put(format!("v{version} {path}\n").repeat(1 + i % 7)),
                mode: if i % 11 == 0 {
                    Mode::Executable
                } else {
                    Mode::File
                },
            }
        })
        .collect();
    changes.push(Change::Put {
        path: RepoPath::parse("README.md").unwrap(),
        content: content.put(format!("readme v{version}")),
        mode: Mode::File,
    });
    changes
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("javelin");
    let machine = Machine::init(&root).unwrap();
    let repo = machine.repo(&RepoName::parse("app").unwrap()).unwrap();
    let mut content = MemoryContent::default();
    let changes = base_changes(1, &mut content);
    let mut drain = Drain::new(&machine);
    repo.bases()
        .build(1, &changes, &content, &mut drain)
        .unwrap();
    let files = files_of(&changes);
    Fixture {
        _dir: dir,
        root,
        machine,
        repo,
        content,
        files,
    }
}

fn files_of(changes: &[Change]) -> BTreeMap<String, ContentId> {
    changes
        .iter()
        .map(|change| match change {
            Change::Put { path, content, .. } => (path.to_string(), *content),
            Change::Delete { path } => panic!("{path}"),
        })
        .collect()
}

/// The scope tests use where the volume can't clone: two folders and a file.
fn scope() -> Scope {
    Scope::sparse([
        RepoPath::parse("pkg1").unwrap(),
        RepoPath::parse("pkg3/src").unwrap(),
        RepoPath::parse("README.md").unwrap(),
    ])
}

/// Full where the volume clones, the sparse scope elsewhere.
fn default_scope(machine: &Machine) -> Scope {
    match machine.volume().tier() {
        Tier::Clone => Scope::full(),
        Tier::SparseOnly => scope(),
    }
}

fn in_scope(path: &str, scope: &Scope) -> bool {
    scope.in_scope(&RepoPath::parse(path).unwrap())
}

/// Every file of `dir`, as repo paths to content IDs.
fn tree_of(dir: &Path) -> BTreeMap<String, ContentId> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if entry.file_type().unwrap().is_dir() {
                stack.push((entry.path(), rel));
            } else {
                out.insert(rel, ContentId::of(&fs::read(entry.path()).unwrap()));
            }
        }
    }
    out
}

fn expected(files: &BTreeMap<String, ContentId>, scope: &Scope) -> BTreeMap<String, ContentId> {
    files
        .iter()
        .filter(|(path, _)| in_scope(path, scope))
        .map(|(p, c)| (p.clone(), *c))
        .collect()
}

#[test]
fn create_returns_its_id_with_the_record_durable_before_materializing() {
    let f = fixture();
    let mut drain = Drain::new(&f.machine);
    let scope = default_scope(&f.machine);
    let created = f
        .repo
        .create(
            CreateOptions {
                scope: scope.clone(),
                dependency_key: Some("lock-abc".into()),
                lazy: false,
            },
            &mut drain,
        )
        .unwrap();
    assert!(!created.spare);
    // On return: the record is on disk, materializing, charged once; no folder, no intent.
    let record = f.repo.layer(&created.id).unwrap();
    assert_eq!(record.state, LayerState::Materializing);
    assert_eq!(record.dependency_key.as_deref(), Some("lock-abc"));
    assert_eq!(record.base, 1);
    assert!(!f.repo.work_dir(&created.id).exists());
    assert_eq!(
        fs::read_dir(f.repo.layout().intents_dir()).unwrap().count(),
        0
    );
    let budget = f.machine.budget().record().unwrap();
    assert_eq!(
        budget.charges[&layer_key(&created.id)].entries,
        record.entries
    );
    assert!(budget.reservations.is_empty());
    let index = f.repo.bases().index(1).unwrap();
    let want = match scope.prefixes() {
        None => index.entries(),
        Some(prefixes) => index
            .scope_entries(&prefixes.iter().cloned().collect::<Vec<_>>())
            .unwrap(),
    };
    assert_eq!(record.entries, want);

    let done = f.repo.materialize(&created.id, &mut drain).unwrap();
    let report = done.clone.unwrap();
    assert_eq!(f.repo.layer(&created.id).unwrap().state, LayerState::Live);
    assert_eq!(
        tree_of(&f.repo.work_dir(&created.id)),
        expected(&f.files, &scope)
    );
    match f.machine.volume().tier() {
        Tier::Clone => assert_eq!(report.copied_bytes, 0),
        Tier::SparseOnly => assert!(report.copied_bytes > 0),
    }
    // Materializing again is a no-op, and the charge is still counted once.
    assert!(
        f.repo
            .materialize(&created.id, &mut drain)
            .unwrap()
            .clone
            .is_none()
    );
    assert_eq!(f.machine.budget().record().unwrap().used(), record.entries);
}

#[test]
fn a_write_in_a_layer_never_changes_the_base_or_a_sibling() {
    let f = fixture();
    let mut drain = Drain::new(&f.machine);
    let scope = default_scope(&f.machine);
    let options = CreateOptions {
        scope: scope.clone(),
        ..CreateOptions::default()
    };
    let a = f.repo.create(options.clone(), &mut drain).unwrap().id;
    let b = f.repo.create(options, &mut drain).unwrap().id;
    // A sparse sibling, on every tier.
    let c = f
        .repo
        .create(
            CreateOptions {
                scope: self::scope(),
                ..CreateOptions::default()
            },
            &mut drain,
        )
        .unwrap()
        .id;
    f.repo.materialize(&c, &mut drain).unwrap();
    f.repo.materialize(&a, &mut drain).unwrap();
    f.repo.materialize(&b, &mut drain).unwrap();
    let base = f
        .machine
        .layout()
        .repo(&RepoName::parse("app").unwrap())
        .base_copy(1);
    let before = tree_of(&base);
    let work = f.repo.work_dir(&a);
    fs::write(work.join("README.md"), b"changed in a").unwrap();
    fs::write(work.join("pkg1/new.rs"), b"new").unwrap();
    fs::remove_file(work.join("pkg1/src/m0/file6.rs")).unwrap_or(());
    assert_eq!(tree_of(&base), before);
    assert_eq!(tree_of(&f.repo.work_dir(&b)), expected(&f.files, &scope));
    assert_eq!(
        tree_of(&f.repo.work_dir(&c)),
        expected(&f.files, &self::scope())
    );
    assert_eq!(fs::read(base.join("README.md")).unwrap(), b"readme v1");
    // A Layer's root is writable even though the base copy's is not.
    fs::write(f.repo.work_dir(&c).join("top.txt"), b"x").unwrap();
}

/// Physical location of a file's first byte, to prove two files share their data.
#[cfg(target_os = "macos")]
fn shares_data(a: &Path, b: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let offset = |path: &Path| {
        let file = fs::File::open(path).unwrap();
        // SAFETY: zeroed log2phys is a valid in/out buffer for F_LOG2PHYS_EXT.
        let mut l2p: libc::log2phys = unsafe { std::mem::zeroed() };
        l2p.l2p_contigbytes = 4096;
        // SAFETY: the descriptor is open and `l2p` is the struct this command fills.
        let status = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_LOG2PHYS_EXT, &raw mut l2p) };
        assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
        l2p.l2p_devoffset
    };
    offset(a) == offset(b)
}

/// FIEMAP marks extents another file also references as shared.
#[cfg(target_os = "linux")]
fn shares_data(a: &Path, _: &Path) -> bool {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Extent {
        logical: u64,
        physical: u64,
        length: u64,
        reserved64: [u64; 2],
        flags: u32,
        reserved: [u32; 3],
    }
    #[repr(C)]
    struct Fiemap {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        reserved: u32,
        extents: [Extent; 1],
    }
    const FS_IOC_FIEMAP: libc::Ioctl = 0xc020_660b as libc::Ioctl;
    const FIEMAP_FLAG_SYNC: u32 = 1;
    const FIEMAP_EXTENT_SHARED: u32 = 0x2000;
    let file = fs::File::open(a).unwrap();
    let mut map = Fiemap {
        start: 0,
        length: u64::MAX,
        flags: FIEMAP_FLAG_SYNC,
        mapped: 0,
        count: 1,
        reserved: 0,
        extents: [Extent::default()],
    };
    // SAFETY: the descriptor is open and `map` has room for the one extent it asks for.
    let status = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP, &raw mut map) };
    assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
    map.mapped == 1 && map.extents[0].flags & FIEMAP_EXTENT_SHARED != 0
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn shares_data(_: &Path, _: &Path) -> bool {
    false
}

#[test]
fn a_full_layer_shares_the_bases_data_or_is_refused_on_a_sparse_only_volume() {
    let f = fixture();
    let mut drain = Drain::new(&f.machine);
    // One large file, so it has real extents rather than inline data.
    let mut content = MemoryContent::default();
    let mut changes = base_changes(2, &mut content);
    changes.push(Change::Put {
        path: RepoPath::parse("big.bin").unwrap(),
        content: content.put(vec![0x5a; 1 << 20]),
        mode: Mode::File,
    });
    f.repo
        .bases()
        .build(2, &changes, &content, &mut drain)
        .unwrap();
    let full = f.repo.create(CreateOptions::default(), &mut drain);
    match f.machine.volume().tier() {
        Tier::Clone => {
            let id = full.unwrap().id;
            let report = f.repo.materialize(&id, &mut drain).unwrap().clone.unwrap();
            assert_eq!(report.copied_bytes, 0);
            let base = f
                .machine
                .layout()
                .repo(&RepoName::parse("app").unwrap())
                .base_copy(2);
            let work = f.repo.work_dir(&id);
            assert!(shares_data(&work.join("big.bin"), &base.join("big.bin")));
            // A write in the clone gets its own blocks.
            fs::write(work.join("big.bin"), vec![1u8; 1 << 20]).unwrap();
            assert_eq!(fs::read(base.join("big.bin")).unwrap(), vec![0x5a; 1 << 20]);
        }
        Tier::SparseOnly => {
            let error = full.unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unsupported, "{error}");
            // Nothing of the refused create is left.
            assert!(f.repo.layers().unwrap().is_empty());
            assert_eq!(f.machine.budget().record().unwrap().used(), 0);
        }
    }
}

/// tmpfs is on every Linux machine and can't clone: a full Layer there is refused, and a
/// sparse one is a reported copy.
#[cfg(target_os = "linux")]
#[test]
fn on_tmpfs_full_layers_are_refused_and_a_scope_is_a_reported_copy() {
    let dir = tempfile::tempdir_in("/dev/shm").unwrap();
    let machine = Machine::init(dir.path().join("javelin")).unwrap();
    assert_eq!(machine.volume().tier(), Tier::SparseOnly);
    assert_eq!(machine.volume().report().filesystem, "tmpfs");
    let repo = machine.repo(&RepoName::parse("app").unwrap()).unwrap();
    let mut content = MemoryContent::default();
    let changes = base_changes(1, &mut content);
    let mut drain = Drain::new(&machine);
    repo.bases()
        .build(1, &changes, &content, &mut drain)
        .unwrap();
    let error = repo
        .create(CreateOptions::default(), &mut drain)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Unsupported);
    let id = repo
        .create(
            CreateOptions {
                scope: scope(),
                ..CreateOptions::default()
            },
            &mut drain,
        )
        .unwrap()
        .id;
    let report = repo.materialize(&id, &mut drain).unwrap().clone.unwrap();
    assert_eq!(report.strategy, crate::Strategy::Copy);
    assert!(report.copied_bytes > 0);
    assert!(repo.refill_spares(&mut drain).unwrap() == 0);
}

#[test]
fn lazy_layers_register_and_materialize_nothing_until_first_use() {
    let f = fixture();
    let mut drain = Drain::new(&f.machine);
    let scope = scope();
    let created = f
        .repo
        .create(
            CreateOptions {
                scope: scope.clone(),
                lazy: true,
                ..CreateOptions::default()
            },
            &mut drain,
        )
        .unwrap();
    assert_eq!(created.record.state, LayerState::Lazy);
    assert!(!f.repo.work_dir(&created.id).exists());
    assert_eq!(f.machine.budget().record().unwrap().used(), 0);
    f.repo.materialize(&created.id, &mut drain).unwrap();
    let record = f.repo.layer(&created.id).unwrap();
    assert_eq!(record.state, LayerState::Live);
    assert_eq!(f.machine.budget().record().unwrap().used(), record.entries);
    assert_eq!(
        tree_of(&f.repo.work_dir(&created.id)),
        expected(&f.files, &scope)
    );
}

#[test]
fn a_create_at_the_disk_reserve_refuses_with_disk_full() {
    let f = fixture();
    crate::Volume::set_reserve(f.machine.layout(), Some(u64::MAX)).unwrap();
    let machine = Machine::open(&f.root).unwrap();
    let repo = machine.repo(&RepoName::parse("app").unwrap()).unwrap();
    let mut drain = Drain::new(&machine);
    let error = repo
        .create(CreateOptions::default(), &mut drain)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::DiskFull);
}

#[test]
fn spares_are_claimed_by_exactly_one_of_several_concurrent_creates() {
    let f = fixture();
    let mut drain = Drain::new(&f.machine);
    let made = f.repo.refill_spares(&mut drain).unwrap();
    if f.machine.volume().tier() == Tier::SparseOnly {
        // No full Layers there, so no spares.
        assert_eq!(made, 0);
        return;
    }
    assert_eq!(made, crate::SPARES);
    assert_eq!(f.repo.refill_spares(&mut drain).unwrap(), 0);
    let entries = f.repo.bases().index(1).unwrap().entries();
    assert_eq!(
        f.machine.budget().record().unwrap().used(),
        entries * crate::SPARES as u64
    );
    let creates: Vec<_> = (0..6)
        .map(|_| {
            let repo = f.repo.clone();
            let mut drain = drain.clone();
            std::thread::spawn(move || repo.create(CreateOptions::default(), &mut drain).unwrap())
        })
        .collect();
    let created: Vec<_> = creates.into_iter().map(|t| t.join().unwrap()).collect();
    let claimed: Vec<_> = created.iter().filter(|c| c.spare).collect();
    assert_eq!(claimed.len(), crate::SPARES);
    for c in &claimed {
        assert_eq!(c.record.state, LayerState::Live);
        assert_eq!(tree_of(&f.repo.work_dir(&c.id)), f.files);
    }
    assert!(f.repo.spares(1).unwrap().is_empty());
    // Spare charges moved onto the Layers: every Layer charged once, nothing else.
    let budget = f.machine.budget().record().unwrap();
    assert!(budget.charges.values().all(|c| c.kind == ChargeKind::Layer));
    assert_eq!(budget.charges.len(), 6);
    assert_eq!(budget.used(), entries * 6);
    for c in created.iter().filter(|c| !c.spare) {
        f.repo.materialize(&c.id, &mut drain).unwrap();
        assert_eq!(tree_of(&f.repo.work_dir(&c.id)), f.files);
    }
}

#[test]
fn a_base_swap_is_atomic_for_concurrent_creates() {
    let mut f = fixture();
    let mut drain = Drain::new(&f.machine);
    let scope = default_scope(&f.machine);
    let mut versions = BTreeMap::from([(1u64, f.files.clone())]);
    let mut builds = Vec::new();
    for version in 2..=4u64 {
        let changes = base_changes(version, &mut f.content);
        versions.insert(version, files_of(&changes));
        builds.push((version, changes));
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let creators: Vec<_> = (0..3)
        .map(|_| {
            let (repo, mut drain, scope, stop) =
                (f.repo.clone(), drain.clone(), scope.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut made = Vec::new();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || made.len() < 2 {
                    let id = repo
                        .create(
                            CreateOptions {
                                scope: scope.clone(),
                                ..CreateOptions::default()
                            },
                            &mut drain,
                        )
                        .unwrap()
                        .id;
                    repo.materialize(&id, &mut drain).unwrap();
                    made.push(id);
                }
                made
            })
        })
        .collect();
    let content = std::mem::take(&mut f.content);
    for (version, changes) in &builds {
        f.repo
            .bases()
            .build(*version, changes, &content, &mut drain)
            .unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let made: Vec<LayerId> = creators
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    assert!(made.len() >= 6);
    for id in made {
        // Each Layer holds exactly one version, the one its record names.
        let record = f.repo.layer(&id).unwrap();
        assert_eq!(
            tree_of(&f.repo.work_dir(&id)),
            expected(&versions[&record.base], &scope),
            "Layer on base {}",
            record.base
        );
    }
    // Old bases went to the trash once no create held them; their indexes stay.
    let bases = f.machine.layout().repo(&RepoName::parse("app").unwrap());
    f.repo.bases().retire_old(&mut drain).unwrap();
    for version in 1..4 {
        assert!(!bases.base_copy(version).exists(), "{version}");
        assert!(bases.base_index(version).exists());
    }
    assert!(bases.base_copy(4).exists());
}

#[test]
fn recovery_leaves_another_process_intent_that_is_still_being_written() {
    let f = fixture();
    let mut drain = Drain::new(&f.machine);
    let layout = f.machine.layout().repo(&RepoName::parse("app").unwrap());
    // A concurrent create between opening its intent's temporary file and writing it.
    let id = LayerId::generate().unwrap();
    let mut temp = layout.create_intent(&id).into_os_string();
    temp.push(".tmp.4242.0");
    fs::write(&temp, b"").unwrap();
    f.repo.recover(&mut drain).unwrap();
    assert!(
        Path::new(&temp).exists(),
        "another writer's file was touched"
    );
}

#[test]
fn a_base_build_killed_midway_is_undone_and_a_finished_one_is_kept() {
    let f = fixture();
    let mut drain = Drain::new(&f.machine);
    let bases = f.machine.layout().repo(&RepoName::parse("app").unwrap());
    // A build that wrote its intent and part of its folder, then died.
    fs::create_dir(bases.base_building(2)).unwrap();
    fs::write(bases.base_building(2).join("half"), b"x").unwrap();
    fs::write(
        bases.base_intent(),
        br#"{"version":2,"from":1,"stage":"building"}"#,
    )
    .unwrap();
    f.repo.bases().recover(&mut drain).unwrap();
    assert!(!bases.base_building(2).exists());
    assert!(!bases.base_intent().exists());
    assert_eq!(f.repo.bases().current().unwrap(), Some(1));
    // A missing source file fails the build before anything is swapped.
    let mut content = MemoryContent::default();
    let changes = base_changes(2, &mut content);
    content.0.remove(&match &changes[3] {
        Change::Put { content, .. } => *content,
        Change::Delete { .. } => unreachable!(),
    });
    assert!(
        f.repo
            .bases()
            .build(2, &changes, &content, &mut drain)
            .is_err()
    );
    assert_eq!(f.repo.bases().current().unwrap(), Some(1));
    f.repo.bases().recover(&mut drain).unwrap();
    assert!(!bases.base_building(2).exists());
    // Damaged bytes from the store fail their hash check.
    let mut bad = MemoryContent::default();
    let changes = base_changes(2, &mut bad);
    for bytes in bad.0.values_mut() {
        bytes.push(b'!');
    }
    let error = f
        .repo
        .bases()
        .build(2, &changes, &bad, &mut drain)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Corrupt);
    assert_eq!(f.repo.bases().current().unwrap(), Some(1));
}

#[test]
fn budget_exceeded_runs_the_pressure_order_then_names_the_layers_to_close() {
    let f = fixture();
    let mut drain = Drain::new(&f.machine);
    let budget = f.machine.budget();
    let scope = default_scope(&f.machine);
    let options = CreateOptions {
        scope,
        ..CreateOptions::default()
    };
    let small = f.repo.create(options.clone(), &mut drain).unwrap();
    let big = f.repo.create(options.clone(), &mut drain).unwrap();
    // Make "big" the larger charge, then cap the budget just above what exists.
    budget
        .recharge_layer(big.id, 5_000, f.repo.layout().layer(&big.id).dir())
        .unwrap();
    let spare_dir = f.repo.layout().spares_dir().join("00000000000000000001-x");
    fs::create_dir(&spare_dir).unwrap();
    budget
        .charge(
            "spare/app/00000000000000000001-x",
            crate::Charge {
                kind: ChargeKind::Spare,
                entries: 50,
                layer: None,
                path: Some(spare_dir.clone()),
            },
        )
        .unwrap();
    let used = budget.record().unwrap().used();
    budget.set_total(used + 10).unwrap();
    let request =
        |entries| Request::layer(LayerId::generate().unwrap(), entries, Path::new("/none"));

    // Dropping the spare is enough: no later step runs.
    let reserved = budget.admit(&request(40), &mut drain).unwrap();
    assert_eq!(drain.calls(), ["trash"]);
    assert!(!spare_dir.exists());
    budget.release(&reserved).unwrap();

    // Nothing frees anything: every step runs, in order, then the refusal names the fewest
    // Layers whose closing would cover the shortfall, largest first.
    drain.calls.lock().unwrap().clear();
    let error = budget.admit(&request(3_000), &mut drain).unwrap_err();
    assert_eq!(drain.calls(), ["evict", "warm", "hibernate"]);
    let Error::BudgetExceeded { needed, close, .. } = &error else {
        panic!("{error}");
    };
    assert_eq!(*needed, 3_000);
    assert_eq!(close, &vec![big.id]);
    assert_eq!(error.code(), ErrorCode::BudgetExceeded);
    assert!(error.to_string().contains(&big.id.to_string()));
    let error = budget.admit(&request(6_000), &mut drain).unwrap_err();
    let Error::BudgetExceeded { close, .. } = &error else {
        panic!("{error}")
    };
    assert_eq!(close, &vec![big.id, small.id]);

    // Hibernation frees enough: the steps before it ran, nothing after.
    drain.calls.lock().unwrap().clear();
    drain
        .frees
        .lock()
        .unwrap()
        .insert("hibernate", vec![layer_key(&big.id)]);
    budget.admit(&request(3_000), &mut drain).unwrap();
    assert_eq!(drain.calls(), ["evict", "warm", "hibernate"]);
}

#[test]
fn trash_held_entries_are_waited_for_before_hibernating() {
    let f = fixture();
    let budget = f.machine.budget();
    let mut drain = Drain::new(&f.machine);
    budget
        .charge(
            "trash/x",
            crate::Charge {
                kind: ChargeKind::Trash,
                entries: 100,
                layer: None,
                path: None,
            },
        )
        .unwrap();
    budget.set_total(100).unwrap();
    // The trash drains during the wait: admitted before any tree, warm folder or Layer goes.
    drain
        .frees
        .lock()
        .unwrap()
        .insert("wait_for_trash", vec!["trash/x".into()]);
    let request = Request::layer(LayerId::generate().unwrap(), 60, Path::new("/none"));
    budget.admit(&request, &mut drain).unwrap();
    assert_eq!(drain.calls(), ["wait_for_trash"]);
    // A trash that frees nothing is waited on between every later step.
    let mut drain = Drain::new(&f.machine);
    budget
        .charge(
            "trash/y",
            crate::Charge {
                kind: ChargeKind::Trash,
                entries: 30,
                layer: None,
                path: None,
            },
        )
        .unwrap();
    let request = Request::layer(LayerId::generate().unwrap(), 30, Path::new("/none"));
    let error = budget.admit(&request, &mut drain).unwrap_err();
    assert_eq!(error.code(), ErrorCode::BudgetExceeded);
    assert_eq!(
        drain.calls(),
        [
            "wait_for_trash",
            "evict",
            "wait_for_trash",
            "warm",
            "wait_for_trash",
            "hibernate",
            "wait_for_trash"
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_built_base_is_in_place_with_a_read_only_root() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    let bases = f.machine.layout().repo(&RepoName::parse("app").unwrap());
    let copy = bases.base_copy(1);
    assert!(!bases.base_building(1).exists());
    assert_eq!(
        fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert!(fs::write(copy.join("stray"), b"x").is_err());
}

// The recount is keyed by the boot ID, which is read on macOS and Linux only.
#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn after_a_restart_layer_and_spare_charges_are_recounted_from_records_and_folders() {
    let f = fixture();
    let mut drain = Drain::new(&f.machine);
    let scope = default_scope(&f.machine);
    let live = f
        .repo
        .create(
            CreateOptions {
                scope: scope.clone(),
                ..CreateOptions::default()
            },
            &mut drain,
        )
        .unwrap();
    f.repo.materialize(&live.id, &mut drain).unwrap();
    let lazy = f
        .repo
        .create(
            CreateOptions {
                scope,
                lazy: true,
                ..CreateOptions::default()
            },
            &mut drain,
        )
        .unwrap();
    f.repo.recover(&mut drain).unwrap();
    let budget = f.machine.budget();
    let gone = LayerId::generate().unwrap();
    // A power loss dropped the live Layer's charge, kept one for a Layer that no longer
    // exists, and the restart is a new boot.
    budget
        .update(|r| {
            r.charges.remove(&layer_key(&live.id));
            r.charges.insert(
                layer_key(&gone),
                crate::Charge {
                    kind: ChargeKind::Layer,
                    entries: 77,
                    layer: Some(gone),
                    path: Some(f.repo.layout().layer(&gone).dir().to_path_buf()),
                },
            );
            r.charges.insert(
                layer_key(&lazy.id),
                crate::Charge {
                    kind: ChargeKind::Layer,
                    entries: 5,
                    layer: Some(lazy.id),
                    path: Some(f.repo.layout().layer(&lazy.id).dir().to_path_buf()),
                },
            );
            r.recounted.insert("app".into(), "an earlier boot".into());
            Ok(())
        })
        .unwrap();
    f.repo.recover(&mut drain).unwrap();
    let record = budget.record().unwrap();
    let entries = f.repo.layer(&live.id).unwrap().entries;
    assert_eq!(
        record.charges.keys().collect::<Vec<_>>(),
        [&layer_key(&live.id)]
    );
    assert_eq!(record.used(), entries);
}

// ---- Child processes -------------------------------------------------------------------

const CHILD: &str = "JAVELIN_MACHINE_CHILD";

fn child(task: &str, vars: &[(&str, String)]) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "tests::child_entry",
            "--nocapture",
            "--test-threads",
            "1",
            "-q",
        ])
        .env(CHILD, task)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for (key, value) in vars {
        command.env(key, value);
    }
    command.spawn().unwrap()
}

/// Reads the child's stdout until a line starting with `tag`, returning the rest of it.
fn wait_for(child: &mut Child, tag: &str) -> String {
    let stdout = child.stdout.as_mut().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "child exited before {tag}"
        );
        if let Some(rest) = line.trim_end().strip_prefix(tag) {
            return rest.trim().to_owned();
        }
    }
}

#[cfg(unix)]
fn kill_self() -> ! {
    // SAFETY: sends SIGKILL to this process; nothing runs after it is delivered.
    unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    // The signal can land a moment after kill returns; wait for it without doing anything.
    loop {
        std::thread::park();
    }
}

/// Not a test of its own: the entry point child processes run. Without the variable set it
/// does nothing.
#[test]
fn child_entry() {
    let Ok(task) = std::env::var(CHILD) else {
        return;
    };
    let var = |key: &str| std::env::var(key).unwrap();
    let machine = Machine::open(var("ROOT")).unwrap();
    match task.as_str() {
        #[cfg(unix)]
        "create" => {
            let repo = machine.repo(&RepoName::parse("app").unwrap()).unwrap();
            let mut drain = Drain::new(&machine);
            let stop_at = var("STEP");
            let mut at = |step: Step| {
                if format!("{step:?}") == stop_at {
                    kill_self();
                }
            };
            let scope = if var("SCOPE") == "full" {
                Scope::full()
            } else {
                scope()
            };
            let created = repo
                .create_observed(
                    CreateOptions {
                        scope,
                        ..CreateOptions::default()
                    },
                    &mut drain,
                    &mut at,
                )
                .unwrap();
            repo.materialize_observed(&created.id, &mut drain, &mut at)
                .unwrap();
        }
        "reserve" => {
            let (entries, count): (u64, u32) = (
                var("ENTRIES").parse().unwrap(),
                var("COUNT").parse().unwrap(),
            );
            let mut admitted = 0;
            for _ in 0..count {
                let request = Request {
                    entries,
                    key: format!("other/{}", LayerId::generate().unwrap()),
                    kind: ChargeKind::Other,
                    layer: None,
                    path: None,
                    leader: None,
                    group: None,
                    on_stale: StaleRule::Release,
                };
                if machine.budget().try_reserve(&request).unwrap().is_ok() {
                    admitted += 1;
                }
            }
            println!("ADMITTED {admitted}");
            hold();
        }
        "slot" => {
            let slot = Slots::new(machine.layout(), LimitKind::Clones)
                .acquire(machine.layout())
                .unwrap();
            println!("HELD {}", slot.index);
            hold();
        }
        other => panic!("unknown child task {other}"),
    }
}

/// Blocks until the parent closes stdin or kills this process.
fn hold() {
    std::io::stdout().flush().unwrap();
    let mut sink = String::new();
    let _ = std::io::stdin().read_line(&mut sink);
}

/// After recovery, the repo holds either nothing of the killed create or one complete live
/// Layer, charged exactly once, with no reservation, intent or partial folder left.
#[cfg(unix)]
fn assert_whole(f: &Fixture, scope: &Scope, step: &str) -> usize {
    let layers = f.repo.layers().unwrap();
    assert!(layers.len() <= 1, "{step}: {layers:?}");
    let ids = f.repo.layer_ids().unwrap();
    assert_eq!(ids.len(), layers.len(), "{step}: a folder without a record");
    assert_eq!(
        fs::read_dir(f.repo.layout().intents_dir()).unwrap().count(),
        0,
        "{step}"
    );
    let budget = f.machine.budget().record().unwrap();
    assert!(
        budget.reservations.is_empty(),
        "{step}: {:?}",
        budget.reservations
    );
    let layer_charges: Vec<_> = budget
        .charges
        .iter()
        .filter(|(_, c)| c.kind == ChargeKind::Layer)
        .collect();
    assert_eq!(layer_charges.len(), layers.len(), "{step}");
    for record in &layers {
        assert_eq!(record.state, LayerState::Live, "{step}");
        assert_eq!(
            budget.charges[&layer_key(&record.id)].entries,
            record.entries,
            "{step}"
        );
        let paths = f.repo.layout().layer(&record.id);
        assert!(!paths.work_partial().exists(), "{step}");
        assert_eq!(tree_of(&paths.folder), expected(&f.files, scope), "{step}");
    }
    layers.len()
}

#[cfg(unix)]
fn kill_at(f: &Fixture, scope_name: &str, step: Step) {
    let mut child = child(
        "create",
        &[
            ("ROOT", f.root.display().to_string()),
            ("STEP", format!("{step:?}")),
            ("SCOPE", scope_name.into()),
        ],
    );
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGKILL), "{step:?} never ran");
}

#[cfg(unix)]
#[test]
fn a_create_killed_at_any_step_is_finished_or_removed_by_the_next_command() {
    use Step::*;
    let f = fixture();
    let scope_name = match f.machine.volume().tier() {
        Tier::Clone => "full",
        Tier::SparseOnly => "sparse",
    };
    let scope = if scope_name == "full" {
        Scope::full()
    } else {
        scope()
    };
    let mut drain = Drain::new(&f.machine);
    for (step, survives) in [
        (Intent, false),
        (Folders, false),
        (Reserved, false),
        (Record, true),
        (Charged, true),
        (Returned, true),
        (SlotTaken, true),
        (Cloned, true),
        (Renamed, true),
        (Live, true),
    ] {
        kill_at(&f, scope_name, step);
        let recovered = f.repo.recover(&mut drain).unwrap();
        let count = assert_whole(&f, &scope, &format!("{step:?}"));
        assert_eq!(count, usize::from(survives), "{step:?}: {recovered:?}");
        // A second recovery finds nothing to do.
        assert_eq!(
            f.repo.recover(&mut drain).unwrap(),
            crate::Recovered::default()
        );
        for record in f.repo.layers().unwrap() {
            fs::rename(
                f.repo.layout().layer(&record.id).dir(),
                f.root.join(format!("closed-{}", record.id)),
            )
            .unwrap();
            f.machine.budget().uncharge(&layer_key(&record.id)).unwrap();
        }
    }
}

#[cfg(unix)]
#[test]
fn a_create_killed_while_claiming_a_spare_is_finished_by_the_next_command() {
    let f = fixture();
    if f.machine.volume().tier() == Tier::SparseOnly {
        return;
    }
    let mut drain = Drain::new(&f.machine);
    for step in [Step::Record, Step::SpareClaimed, Step::Charged] {
        f.repo.refill_spares(&mut drain).unwrap();
        kill_at(&f, "full", step);
        f.repo.recover(&mut drain).unwrap();
        let layers = f.repo.layers().unwrap();
        assert_eq!(layers.len(), 1, "{step:?}");
        let record = &layers[0];
        assert_eq!(record.state, LayerState::Live, "{step:?}");
        assert_eq!(tree_of(&f.repo.work_dir(&record.id)), f.files, "{step:?}");
        // Charged once: the Layer, plus whatever spares are still ready.
        let budget = f.machine.budget().record().unwrap();
        let spares = f.repo.spares(1).unwrap().len() as u64;
        assert_eq!(budget.used(), record.entries * (1 + spares), "{step:?}");
        assert!(budget.reservations.is_empty());
        fs::rename(
            f.repo.layout().layer(&record.id).dir(),
            f.root.join(format!("c-{}", record.id)),
        )
        .unwrap();
        f.machine.budget().uncharge(&layer_key(&record.id)).unwrap();
    }
}

#[test]
fn concurrent_admissions_from_several_processes_never_exceed_the_budget() {
    let f = fixture();
    f.machine.budget().set_total(1_000).unwrap();
    let vars = [
        ("ROOT", f.root.display().to_string()),
        ("ENTRIES", "40".to_string()),
        ("COUNT", "12".to_string()),
    ];
    let mut children: Vec<Child> = (0..4).map(|_| child("reserve", &vars)).collect();
    let admitted: u64 = children
        .iter_mut()
        .map(|c| wait_for(c, "ADMITTED").parse::<u64>().unwrap())
        .sum();
    // 48 tries for 25 places: every place is taken, none twice.
    assert_eq!(admitted, 25);
    let record = f.machine.budget().record().unwrap();
    assert_eq!(record.reservations.len(), 25);
    assert!(record.used() <= record.total);
    for mut c in children {
        c.kill().unwrap();
        c.wait().unwrap();
    }
    // Killed reservers' reservations are found stale by the next taker of the lock.
    #[cfg(unix)]
    {
        let record = f.machine.budget().record().unwrap();
        assert!(record.reservations.is_empty());
        assert_eq!(record.used(), 0);
    }
}

#[cfg(unix)]
#[test]
fn a_killed_slot_holder_frees_its_slot() {
    let f = fixture();
    let layout = f.machine.layout();
    let mut file = LimitsFile::load(layout).unwrap();
    file.limits.clones = 1;
    file.store(layout).unwrap();
    let slots = Slots::new(layout, LimitKind::Clones);
    let mut holder = child("slot", &[("ROOT", f.root.display().to_string())]);
    wait_for(&mut holder, "HELD");
    assert_eq!(slots.held().unwrap(), 1);
    assert!(slots.try_acquire(layout).unwrap().is_none());
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(slots.held().unwrap(), 0);
    assert!(slots.try_acquire(layout).unwrap().is_some());
}

#[cfg(unix)]
#[test]
fn a_dead_reservers_layer_reservation_becomes_its_charge_only_if_its_record_exists() {
    let f = fixture();
    let budget = f.machine.budget();
    let dead = crate::Owner {
        pid: u32::MAX - 7,
        start: 1,
        boot: crate::record::current_boot(),
    };
    let record = f.root.join("exists.json");
    fs::write(&record, b"{}").unwrap();
    let with = LayerId::generate().unwrap();
    let without = LayerId::generate().unwrap();
    budget
        .update(|r| {
            for (id, path) in [
                (with, record.clone()),
                (without, f.root.join("absent.json")),
            ] {
                let n = r.next_id;
                r.next_id += 1;
                r.reservations.insert(
                    n,
                    crate::Reservation {
                        entries: 9,
                        key: layer_key(&id),
                        kind: ChargeKind::Layer,
                        layer: Some(id),
                        path: None,
                        owner: dead.clone(),
                        leader: None,
                        group: None,
                        on_stale: StaleRule::ChargeIfExists { path },
                    },
                );
            }
            Ok(())
        })
        .unwrap();
    let now = budget.record().unwrap();
    assert!(now.reservations.is_empty());
    assert_eq!(now.charges.keys().collect::<Vec<_>>(), [&layer_key(&with)]);
}
