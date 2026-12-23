//! What storage costs: the peer cache on every update, and each engine's opening, saving and looking up with 100,000
//! peers kept: `cargo bench --bench storage --features "unstable-raw sqlite redb"`. Each line gives the best, the
//! median and the worst round. Engines write to the temporary directory, so its disk is part of a save's time.

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use vaegram::Client;
use vaegram::raw::{Deserializable, Identifiable, Serializable, base, types};
use vaegram::storage::{FileStorage, PeerRecord, SessionData, Storage, StoredState, UpdateState};

const STORED: i64 = 100_000;
const CACHED: i64 = 50_000;
/// Peers the store thread writes at once when a bot is busy.
const FLUSH: usize = 512;
const CHANNELS: i64 = 500;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(at) = args.iter().position(|a| a == "--memory-of") {
        return memory_of(Path::new(&args[at + 1]));
    }
    println!("{:<44} {:>10} {:>10} {:>10}", "case", "best", "median", "worst");
    cache();
    let dir = std::env::temp_dir().join(format!("vaegram-bench-storage-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    files(&dir);
    engine("file", || Arc::new(FileStorage::new(dir.join("engine"))));
    #[cfg(feature = "sqlite")]
    engine("sqlite", || Arc::new(vaegram::storage::SqliteStorage::new(dir.join("engine.sqlite"))));
    #[cfg(feature = "redb")]
    engine("redb", || Arc::new(vaegram::storage::RedbStorage::new(dir.join("engine.redb"))));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Runs `round` nine times; it returns how long its `ops` operations took together.
fn case(name: &str, ops: usize, mut round: impl FnMut() -> Duration) {
    let mut each: Vec<f64> = (0..9).map(|_| round().as_nanos() as f64 / ops as f64).collect();
    each.sort_by(f64::total_cmp);
    let shown = |ns: f64| match ns {
        ns if ns < 1e4 => format!("{ns:.0} ns"),
        ns if ns < 1e6 => format!("{:.1} us", ns / 1e3),
        ns => format!("{:.2} ms", ns / 1e6),
    };
    println!("{name:<44} {:>10} {:>10} {:>10}", shown(each[0]), shown(each[4]), shown(each[8]));
}

fn timed<T>(f: impl FnOnce() -> T) -> Duration {
    let start = Instant::now();
    black_box(f());
    start.elapsed()
}

fn wait<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Handle::current().block_on(future)
}

fn id(n: i64) -> i64 {
    1_000_000_000 + n * 7919
}

/// Every second user has a username, as roughly in public groups.
fn username(n: i64) -> Option<String> {
    (n % 2 == 0).then(|| format!("some_user_{n}"))
}

fn user(n: i64) -> base::User {
    let mut b = Vec::new();
    types::User::CONSTRUCTOR_ID.serialize(&mut b);
    // flags: access_hash (bit 0), first_name (bit 1) and username (bit 3)
    let name = username(n);
    (if name.is_some() { 0b1011u32 } else { 0b0011 }).serialize(&mut b);
    0u32.serialize(&mut b);
    id(n).serialize(&mut b);
    (n * 31).serialize(&mut b);
    "Someone".to_owned().serialize(&mut b);
    if let Some(name) = name {
        name.serialize(&mut b);
    }
    base::User::deserialize(&mut &b[..]).unwrap()
}

fn record(n: i64, updated: i64) -> PeerRecord {
    let mut p = PeerRecord::new(id(n), n * 31);
    p.usernames = username(n).into_iter().collect();
    p.phone_number = (n % 10 == 0).then(|| format!("1555{n:07}"));
    p.updated = updated;
    p
}

fn records(updated: i64) -> Vec<PeerRecord> {
    (0..STORED).map(|n| record(n, updated + n % 1000)).collect()
}

fn state(pts: i32) -> StoredState {
    let update = UpdateState::new(pts, 0, 1_700_000_000, 1).channels((0..CHANNELS).map(|n| (id(n), pts)));
    StoredState::new(777, Default::default(), Some(update))
}

/// The peer cache as updates and requests use it, one user at a time and in no particular order.
fn cache() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let _inside = runtime.enter();
    let scattered = |n: i64, of: i64| (n * 7_368_787 % of) as usize;
    let past_the_cap: Vec<base::User> = (0..150_000).map(user).collect();
    let users = &past_the_cap[..CACHED as usize];
    let remember = |client: &Client, users: &[base::User]| {
        for n in 0..users.len() as i64 {
            let at = scattered(n, users.len() as i64);
            client.remember_peers(&users[at..at + 1], &[]);
        }
    };
    case("remember a new user", users.len(), || {
        let client = Client::offline();
        timed(|| remember(&client, users))
    });
    let mut longest = Duration::ZERO;
    case("remember a new user, past 100,000", past_the_cap.len(), || {
        let client = Client::offline();
        timed(|| {
            for user in past_the_cap.chunks(1) {
                longest = longest.max(timed(|| client.remember_peers(user, &[])));
            }
        })
    });
    println!("{:<44} {:>10.2} ms", "  the longest single call of those", longest.as_secs_f64() * 1e3);

    let client = Client::offline();
    remember(&client, users);
    let named: Vec<base::User> = (0..CACHED).step_by(2).map(user).collect();
    let nameless: Vec<base::User> = (1..CACHED).step_by(2).map(user).collect();
    case("remember a known user with a username", named.len(), || timed(|| remember(&client, &named)));
    case("remember a known user without one", nameless.len(), || timed(|| remember(&client, &nameless)));
    case("resolve a known id", 10_000, || {
        timed(|| {
            wait(async {
                for n in 0..10_000 {
                    black_box(client.resolve_peer(id(scattered(n, CACHED) as i64)).await.unwrap());
                }
            })
        })
    });
    let names: Vec<String> = (0..CACHED).filter_map(username).take(10_000).collect();
    case("resolve a known username", names.len(), || {
        timed(|| {
            wait(async {
                for name in &names {
                    black_box(client.resolve_peer(name.as_str()).await.unwrap());
                }
            })
        })
    });
}

/// What only the session file has: a file grown to twice its live size, its rewrite, and the memory it takes open.
fn files(dir: &Path) {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let _inside = runtime.enter();
    let once: PathBuf = dir.join("once");
    let twice: PathBuf = dir.join("twice");
    for (path, times) in [(&once, 1), (&twice, 2)] {
        let file = FileStorage::new(path);
        wait(file.save_session(&SessionData::new(2, [7; 256]))).unwrap();
        for time in 0..times {
            wait(file.update_peers(&records(time * 10_000))).unwrap();
        }
    }
    case("file: open, every peer written twice", 1, || {
        let file = FileStorage::new(&twice);
        timed(|| wait(file.open()).unwrap())
    });
    let mut all = records(50_000);
    all.extend_from_within(..STORED as usize / 5);
    let file = FileStorage::new(&twice);
    wait(file.open()).unwrap();
    // The first one brings the file, twice its live size here, back to it: from then on every round compacts.
    wait(file.update_peers(&all)).unwrap();
    wait(file.update_peers(&all)).unwrap();
    case("file: save 120,000 peers and compact", 1, || timed(|| wait(file.update_peers(&all)).unwrap()));

    let me = std::env::current_exe().unwrap();
    let out = Command::new(me).arg("--memory-of").arg(&once).output().unwrap();
    print!("{}", String::from_utf8_lossy(&out.stdout));
}

/// Run as a process of its own, so that nothing else has used the heap before.
fn memory_of(path: &Path) {
    let resident = || {
        let pages = std::fs::read_to_string("/proc/self/statm").ok()?;
        pages.split(' ').nth(1)?.parse::<f64>().ok().map(|pages| pages * 4096.0 / 1e6)
    };
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let before = resident();
    let file = FileStorage::new(path);
    runtime.block_on(file.open()).unwrap();
    if let (Some(before), Some(after)) = (before, resident()) {
        println!("{:<44} {:>10.1} MB", "file: memory of an open session", after - before);
    }
}

/// What the store thread asks of an engine, with 100,000 peers in it.
fn engine(name: &str, make: impl Fn() -> Arc<dyn Storage>) {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let _inside = runtime.enter();
    let case = |what: &str, ops: usize, round: &mut dyn FnMut() -> Duration| {
        case(&format!("{name}: {what}"), ops, round);
    };
    {
        let engine = make();
        wait(engine.open()).unwrap();
        wait(engine.save_session(&SessionData::new(2, [7; 256]))).unwrap();
        wait(engine.save_state(&state(1))).unwrap();
        wait(engine.update_peers(&records(0))).unwrap();
        wait(engine.close()).unwrap();
    }
    case("open", 1, &mut || {
        let engine = make();
        let took = timed(|| wait(engine.open()).unwrap());
        wait(engine.close()).unwrap();
        took
    });
    let engine = make();
    wait(engine.open()).unwrap();
    case("load the newest 4096 peers", 1, &mut || timed(|| wait(engine.export_peers(Some(4096))).unwrap()));
    case("find a peer by id", 2000, &mut || {
        timed(|| (0..2000).for_each(|n| drop(black_box(wait(engine.get_peer_by_id(id(n * 47))).unwrap()))))
    });
    let names: Vec<String> = (0..STORED).step_by(50).filter_map(username).collect();
    case("find a peer by username", names.len(), &mut || {
        timed(|| {
            for name in &names {
                black_box(wait(engine.get_peer_by_username(name)).unwrap().expect("a stored name"));
            }
        })
    });
    let mut turn = 0;
    case("save 512 peers", 1, &mut || {
        turn += 1;
        let batch: Vec<PeerRecord> = (0..FLUSH as i64).map(|n| record(n * 91, 100_000 + turn)).collect();
        timed(|| wait(engine.update_peers(&batch)).unwrap())
    });
    let mut pts = 1;
    case("save a state with 500 channels", 1, &mut || {
        pts += 1;
        let state = state(pts);
        timed(|| wait(engine.save_state(&state)).unwrap())
    });
    // As `close` does right after `run` saved the same state.
    let last = state(pts);
    case("save that state again", 1, &mut || timed(|| wait(engine.save_state(&last)).unwrap()));
    wait(engine.close()).unwrap();
}
