//! Whole uploads and downloads through the public API, against the loopback DC of `support/mockdc.rs`.
//! `cargo bench --bench transfers` prints one line per result, each case REPEATS times.
//!
//! The DC runs in a process of its own, so the CPU time and the memory printed are the client's alone (Linux only;
//! 0 elsewhere). Small files go at 40 ms of latency, where the round trips are what they cost; big ones go at none,
//! where the CPU is.

// The session bench uses the rest of it.
#[allow(dead_code)]
#[path = "support/mockdc.rs"]
mod mockdc;

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mockdc::MockDc;
use vaegram::Client;
use vaegram::types::{FileLocation, Upload};

const REPEATS: usize = 3;
const MIB: usize = 1 << 20;
const BIG: usize = 512 * MIB;
/// How many of a small transfer one result is the mean of.
const SMALL_RUNS: u32 = 10;
/// Set to the latency in milliseconds for the process that is the DC.
const DC: &str = "TRANSFERS_BENCH_DC";
const DOCUMENT: &str = "BQACAgQAAxkBAAIENGfeY4AfRquwTL2LpDrzqvFMVNt_AAL6C87kooIPtf__________HgQ";

/// The DC's process, ended with this.
struct Dc(Child, String);

impl Dc {
    fn start(latency_ms: u64) -> Dc {
        let mut dc = Command::new(std::env::current_exe().unwrap())
            .env(DC, latency_ms.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut session = String::new();
        BufReader::new(dc.stdout.take().unwrap()).read_line(&mut session).unwrap();
        Dc(dc, session.trim().to_owned())
    }

    /// A bot's client with the pace off, so what it does itself is what a transfer takes.
    async fn client(&self) -> Client {
        let builder = Client::builder("transfers", 1, "bench").session_string(self.1.as_str());
        let builder = builder.max_download_bytes_per_sec(None).max_upload_bytes_per_sec(None);
        builder.connect().await.unwrap()
    }
}

impl Drop for Dc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(latency_ms: u64) {
    let dc = MockDc::start(Duration::from_millis(latency_ms));
    println!("{}", dc.session_string());
    let _ = std::io::stdin().read(&mut [0]);
}

fn document(size: usize) -> FileLocation {
    let mut location = FileLocation::try_from(DOCUMENT).unwrap();
    (location.dc_id, location.file_size) = (Some(2), Some(size as i64));
    location
}

/// CPU time of this process so far, in the kernel's 10 ms ticks.
fn cpu_ms() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after_name = stat.rsplit(") ").next().unwrap_or_default();
    // utime and stime are fields 14 and 15, and the state after the name is field 3.
    after_name.split(' ').skip(11).take(2).filter_map(|ticks| ticks.parse::<u64>().ok()).sum::<u64>() * 10
}

/// The most memory held since `reset_peak`, in MiB.
fn peak_mib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kib = status.lines().find_map(|l| l.strip_prefix("VmHWM:")?.trim().strip_suffix("kB")?.trim().parse().ok());
    kib.unwrap_or(0u64) / 1024
}

fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

async fn small(case: &str, run: impl AsyncFn()) {
    // Opens the connections, which the next ones find open.
    run().await;
    let start = Instant::now();
    for _ in 0..SMALL_RUNS {
        run().await;
    }
    println!("{case:<24} {:>8.1} ms", start.elapsed().as_secs_f64() * 1000.0 / f64::from(SMALL_RUNS));
}

async fn big(case: &str, run: impl AsyncFn()) {
    run().await;
    reset_peak();
    let (start, cpu) = (Instant::now(), cpu_ms());
    run().await;
    let (took, cpu) = (start.elapsed().as_secs_f64(), cpu_ms() - cpu);
    let mib = (BIG / MIB) as f64;
    let (rate, cpu) = (mib / took, cpu as f64 * 1024.0 / mib);
    println!("{case:<24} {rate:>8.1} MiB/s {cpu:>8.0} CPU ms/GiB {:>6} MiB peak", peak_mib());
}

async fn small_files() {
    let dc = Dc::start(40);
    let client = dc.client().await;
    for size in [1, 4, 16] {
        let data = vec![1; size * MIB];
        let download =
            async || assert_eq!(client.download_media(document(size * MIB)).await.unwrap().len(), data.len());
        small(&format!("download_{size}mib_40ms"), download).await;
        let upload = async || drop(client.upload_file(Upload::bytes("a.bin", &data)).await.unwrap());
        small(&format!("upload_{size}mib_40ms"), upload).await;
    }
}

async fn big_files() {
    let dc = Dc::start(0);
    let client = dc.client().await;
    let path = std::env::temp_dir().join(format!("vaegram-transfers-{}.bin", std::process::id()));
    big("download_to_file", async || client.download_media(document(BIG)).save(&path).await.unwrap()).await;
    big("upload_from_file", async || drop(client.upload_file(path.as_path()).await.unwrap())).await;
    std::fs::remove_file(&path).unwrap();
    big("download_to_memory", async || drop(client.download_media(document(BIG)).await.unwrap())).await;
    let data = vec![1; BIG];
    big("upload_from_memory", async || drop(client.upload_file(Upload::bytes("a.bin", &data)).await.unwrap())).await;
}

fn main() {
    if let Ok(latency_ms) = std::env::var(DC) {
        return serve(latency_ms.parse().unwrap());
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for _ in 0..REPEATS {
        runtime.block_on(async {
            small_files().await;
            big_files().await;
        });
    }
}
