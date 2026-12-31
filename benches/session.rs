//! The full client against a loopback DC (`support/mockdc.rs`) at 0/10/40 ms of added latency.
//! `cargo bench --bench session` prints one JSON line per result. On Linux a line also says what one unit cost the
//! client: `cpu_us` of its threads (the DC's own thread left out) and `packets` it sent.
//! `cargo bench --bench session -- 0 40` runs only those latencies.

#[path = "support/mockdc.rs"]
mod mockdc;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mockdc::{MockDc, get_file};
use vaegram::raw::{base, functions};
use vaegram::{Client, filters};

const LATENCIES_MS: [u64; 3] = [0, 10, 40];
const WINDOW: Duration = Duration::from_secs(2);
const PART: usize = 512 * 1024;
const TRANSFER_PARTS: usize = 256;
const TRANSFER_DEPTH: usize = 8;
const UPDATES: u64 = 20_000;
const ECHOES: u64 = 10_000;
// Pushes stay this far ahead of the handler, so that they and the answers to the echoes, updates too, never overflow
// the client's queue of 1024: this DC has no difference to give, so what that drops never comes.
const PUSH_AHEAD: u64 = 400;
const PUSH_BATCH: u64 = 100;
const PUSH_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_EVERY: Duration = Duration::from_millis(1);
const LONE_ECHOES: u64 = 2_000;
// Long enough for the client's threads to go to sleep between two updates, as a quiet bot's do.
const LONE_PAUSE: Duration = Duration::from_micros(300);

/// CPU time in ns that the threads of this process have used, but for the DC's; 0 off Linux.
fn client_cpu() -> u64 {
    let Ok(threads) = std::fs::read_dir("/proc/self/task") else { return 0 };
    let used = |thread: std::path::PathBuf| {
        let name = std::fs::read_to_string(thread.join("comm")).ok()?;
        let stat = std::fs::read_to_string(thread.join("schedstat")).ok()?;
        (name.trim() != mockdc::THREAD).then(|| stat.split(' ').next()?.parse::<u64>().ok())?
    };
    threads.flatten().filter_map(|t| used(t.path())).sum()
}

/// Runs `work`, which returns how many units it did a second and how many in all, and prints both the rate and what
/// a unit cost.
async fn report(case: &str, latency_ms: u64, unit: &str, mock: &MockDc, work: impl Future<Output = (f64, f64)>) {
    let sent = || mock.stats.packets.load(Ordering::Relaxed);
    let (cpu, packets) = (client_cpu(), sent());
    let (value, done) = work.await;
    let (cpu, packets) = ((client_cpu() - cpu) as f64 / 1000.0 / done, (sent() - packets) as f64 / done);
    println!(
        "{{\"case\":\"{case}\",\"latency_ms\":{latency_ms},\"value\":{value:.1},\"unit\":\"{unit}\",\
         \"cpu_us\":{cpu:.2},\"packets\":{packets:.3}}}"
    );
}

/// Prints VmRSS and VmHWM in KiB; Linux only.
fn report_rss(when: &str) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else { return };
    let field = |name: &str| {
        status.lines().find_map(|l| l.strip_prefix(name)?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
    };
    if let (Some(rss), Some(hwm)) = (field("VmRSS:"), field("VmHWM:")) {
        println!("{{\"case\":\"rss_{when}\",\"rss_kib\":{rss},\"hwm_kib\":{hwm}}}");
    }
}

async fn requests(client: &Client, depth: usize, ping: bool) -> (f64, f64) {
    let done = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let workers: Vec<_> = (0..depth)
        .map(|_| {
            let (client, done) = (client.clone(), done.clone());
            tokio::spawn(async move {
                while start.elapsed() < WINDOW {
                    if ping {
                        client.invoke(&functions::Ping { ping_id: 1 }).await.unwrap();
                    } else {
                        client.invoke(&functions::updates::GetState {}).await.unwrap();
                    }
                    done.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();
    for w in workers {
        w.await.unwrap();
    }
    let done = done.load(Ordering::Relaxed) as f64;
    (done / start.elapsed().as_secs_f64(), done)
}

async fn pushed(mock: &MockDc, seen: impl Fn() -> u64, total: u64) -> (f64, f64) {
    let base = seen();
    let start = Instant::now();
    let mut sent = 0;
    while seen() - base < total {
        while sent < total && sent - (seen() - base) < PUSH_AHEAD {
            mock.push(PUSH_BATCH as u32);
            sent += PUSH_BATCH;
        }
        assert!(start.elapsed() < PUSH_TIMEOUT, "{} of {total} pushes never arrived", total - (seen() - base));
        tokio::time::sleep(POLL_EVERY).await;
    }
    (total as f64 / start.elapsed().as_secs_f64(), total as f64)
}

/// Echoes one update at a time, with `run` awaited in place, as in a `#[tokio::main]` body, or in a task. The rate
/// counts only the time from a push to its reply.
async fn lone_echoes(client: &Client, mock: &Arc<MockDc>, in_place: bool) -> (f64, f64) {
    let (done, waited) = tokio::sync::oneshot::channel();
    let dc = mock.clone();
    // Named as the DC's thread, so that waiting in a loop isn't counted as the client's CPU time.
    let pusher = move || {
        let mut waiting = Duration::ZERO;
        for _ in 0..LONE_ECHOES {
            let sent = dc.stats.sent.load(Ordering::Relaxed);
            let start = Instant::now();
            dc.push(1);
            while dc.stats.sent.load(Ordering::Relaxed) == sent {
                assert!(start.elapsed() < PUSH_TIMEOUT, "an echo never came");
                std::hint::spin_loop();
            }
            waiting += start.elapsed();
            std::thread::sleep(LONE_PAUSE);
        }
        let _ = done.send(waiting);
    };
    std::thread::Builder::new().name(mockdc::THREAD.into()).spawn(pusher).unwrap();
    let waited = if in_place {
        tokio::select! {
            ended = client.run() => panic!("run() ended: {ended:?}"),
            waited = waited => waited,
        }
    } else {
        let client = client.clone();
        let run = tokio::spawn(async move { client.run().await });
        let waited = waited.await;
        run.abort();
        let _ = run.await;
        waited
    };
    (LONE_ECHOES as f64 / waited.expect("the pusher failed").as_secs_f64(), LONE_ECHOES as f64)
}

async fn transfer(client: &Client, upload: bool) -> (f64, f64) {
    let next = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let workers: Vec<_> = (0..TRANSFER_DEPTH)
        .map(|_| {
            let (client, next) = (client.clone(), next.clone());
            tokio::spawn(async move {
                let mut save = functions::upload::SaveBigFilePart {
                    file_id: 1,
                    file_part: 0,
                    file_total_parts: TRANSFER_PARTS as i32,
                    bytes: vec![1; PART],
                };
                loop {
                    let part = next.fetch_add(1, Ordering::Relaxed) as usize;
                    if part >= TRANSFER_PARTS {
                        break;
                    }
                    if upload {
                        save.file_part = part as i32;
                        assert!(client.invoke(&save).await.unwrap());
                    } else {
                        let get = get_file((part * PART) as i64, PART as i32);
                        let base::upload::File::File(f) = client.invoke(&get).await.unwrap() else {
                            panic!("expected upload.file");
                        };
                        assert_eq!(f.bytes.len(), PART);
                    }
                }
            })
        })
        .collect();
    for w in workers {
        w.await.unwrap();
    }
    let done = (TRANSFER_PARTS * PART) as f64 / (1 << 20) as f64;
    (done / start.elapsed().as_secs_f64(), done)
}

async fn bench(latency_ms: u64) {
    let mock = Arc::new(MockDc::start(Duration::from_millis(latency_ms)));
    let client = Client::builder("bench", 1, "bench").session_string(mock.session_string()).connect().await.unwrap();

    for depth in [1, 16, 256] {
        report(&format!("rpc_get_state_d{depth}"), latency_ms, "req/s", &mock, requests(&client, depth, false)).await;
    }
    report("ping_d16", latency_ms, "req/s", &mock, requests(&client, 16, true)).await;

    let seen = Arc::new(AtomicU64::new(0));
    let echo = Arc::new(AtomicBool::new(false));
    let (s, e) = (seen.clone(), echo.clone());
    client.on_message(filters::all(), move |m| {
        s.fetch_add(1, Ordering::Relaxed);
        let echo = e.load(Ordering::Relaxed);
        async move {
            if echo {
                m.reply("pong").await?;
            }
            Ok(())
        }
    });
    let states = mock.stats.states.load(Ordering::Relaxed);
    let runner = tokio::spawn({
        let client = client.clone();
        async move { client.run().await }
    });
    // run() is ready once get_me and getState are answered; updates pushed before that are
    // older than the state and get skipped.
    while mock.stats.states.load(Ordering::Relaxed) == states {
        assert!(!runner.is_finished(), "run() failed");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::sleep(Duration::from_millis(2 * latency_ms + 10)).await;
    pushed(&mock, || seen.load(Ordering::Relaxed), PUSH_BATCH).await;

    let updates = pushed(&mock, || seen.load(Ordering::Relaxed), UPDATES);
    report("updates", latency_ms, "updates/s", &mock, updates).await;
    echo.store(true, Ordering::Relaxed);
    let stats = mock.stats.clone();
    let echoes = pushed(&mock, || stats.sent.load(Ordering::Relaxed), ECHOES);
    report("echo", latency_ms, "round trips/s", &mock, echoes).await;
    echo.store(false, Ordering::Relaxed);

    report("upload", latency_ms, "MiB/s", &mock, transfer(&client, true)).await;
    report("download", latency_ms, "MiB/s", &mock, transfer(&client, false)).await;
    assert_eq!(mock.stats.parts_saved.load(Ordering::Relaxed), TRANSFER_PARTS as u64);
    runner.abort();
    let _ = runner.await;
    // With a delay the wait would be all that is measured.
    if latency_ms == 0 {
        echo.store(true, Ordering::Relaxed);
        for (case, in_place) in [("lone_echo_in_main", true), ("lone_echo_in_task", false)] {
            report(case, latency_ms, "round trips/s", &mock, lone_echoes(&client, &mock, in_place)).await;
        }
    }
    report_rss(&format!("after_{latency_ms}ms"));
}

fn main() {
    report_rss("start");
    let rt = tokio::runtime::Runtime::new().unwrap();
    // Cargo passes a `--bench` of its own too.
    let asked: Vec<u64> = std::env::args().filter_map(|arg| arg.parse().ok()).collect();
    for latency in if asked.is_empty() { LATENCIES_MS.to_vec() } else { asked } {
        rt.block_on(bench(latency));
    }
}
