//! File transfers through the public API: the parts of an upload, the retries a failing part gets, and the chunks
//! of a download. Part sizes, the 10 MB switch and the chunk rules are from
//! <https://core.telegram.org/api/files#uploading-files> and
//! <https://core.telegram.org/api/files#downloading-files>.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use vaegram::session::AutoSleep;
use vaegram::test::{Reply, TestBuilder};
use vaegram::types::Upload;
use vaegram::{Error, RpcError};

/// `PART_SIZE` in save_file.rs: every part of a small or a big file is 512 KiB, the size the page above recommends.
#[cfg(feature = "unstable-raw")]
const PART: usize = 512 * 1024;

/// `MAX_CHUNK` in download_media.rs: a file of unknown size comes in parts of 1 MiB.
#[cfg(feature = "unstable-raw")]
const CHUNK: usize = 1024 * 1024;
const SECOND: Duration = Duration::from_secs(1);

/// The `file_id`, `file_part` and bytes of a part sent as `upload.saveFilePart`, whose fields are the request's
/// after its constructor.
#[cfg(feature = "unstable-raw")]
fn part_of(call: &vaegram::test::RecordedCall) -> (i64, i32, Vec<u8>) {
    use vaegram::raw::Deserializable;

    let body = call.body();
    let file_id = i64::from_le_bytes(body[4..12].try_into().unwrap());
    let file_part = i32::from_le_bytes(body[12..16].try_into().unwrap());
    (file_id, file_part, Vec::from_bytes(&body[16..]).unwrap())
}

/// A file of `PART + 1000` bytes goes as two `upload.saveFilePart`s of one file id, and its bytes are those of the
/// file, in part order.
#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn a_small_file_goes_as_save_file_parts_that_rebuild_it() {
    let (client, recorder) = TestBuilder::new().recording();
    let data: Vec<u8> = (0..PART + 1000).map(|i| i as u8).collect();
    let file = client.upload_file(Upload::bytes("a.bin", &data)).await.unwrap();
    assert_eq!(file.name(), "a.bin");

    let calls = recorder.calls();
    assert!(calls.iter().all(|c| c.method != "upload.saveBigFilePart"), "a small file never goes big");
    let parts: Vec<_> = calls.iter().filter(|c| c.method == "upload.saveFilePart").map(part_of).collect();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts.iter().map(|(_, part, _)| *part).collect::<Vec<_>>(), [0, 1]);
    assert!(parts.iter().all(|(id, ..)| *id == parts[0].0), "one file id for every part");
    assert_eq!((parts[0].2.len(), parts[1].2.len()), (PART, 1000));
    let rebuilt: Vec<u8> = parts.iter().flat_map(|(_, _, bytes)| bytes.iter().copied()).collect();
    assert_eq!(rebuilt, data);
}

/// Just over 10 MB, the size above which the spec says to use `upload.saveBigFilePart`: 21 parts of one file id,
/// `file_total_parts` 21 on each, only the last one short, and the returned file the big `inputFileBig`.
#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn a_big_file_goes_as_save_big_file_parts_naming_their_total() {
    use vaegram::raw::{Deserializable, base};

    let (client, recorder) = TestBuilder::new().user(9, false).recording();
    let data: Vec<u8> = vec![0x5A; 10 * 1024 * 1024 + 3];
    let file = client.upload_file(Upload::bytes("b.bin", &data)).await.unwrap();

    let calls = recorder.calls();
    assert!(calls.iter().all(|c| c.method != "upload.saveFilePart"), "a big file never goes as saveFilePart");
    let parts: Vec<(i64, i32, i32, Vec<u8>)> = calls
        .iter()
        .filter(|c| c.method == "upload.saveBigFilePart")
        .map(|call| {
            let body = call.body();
            let id = i64::from_le_bytes(body[4..12].try_into().unwrap());
            let part = i32::from_le_bytes(body[12..16].try_into().unwrap());
            let total = i32::from_le_bytes(body[16..20].try_into().unwrap());
            (id, part, total, Vec::from_bytes(&body[20..]).unwrap())
        })
        .collect();
    assert_eq!(parts.len(), 21);
    assert_eq!(parts.iter().map(|p| p.1).collect::<Vec<_>>(), (0..21).collect::<Vec<_>>());
    assert!(parts.iter().all(|p| p.2 == 21), "file_total_parts is the whole file's part count");
    assert!(parts.iter().all(|p| p.0 == parts[0].0), "one file id for every part");
    assert!(parts[..20].iter().all(|p| p.3.len() == PART));
    assert_eq!(parts[20].3.len(), 3, "only the last part is short");
    let rebuilt: Vec<u8> = parts.iter().flat_map(|p| p.3.iter().copied()).collect();
    assert_eq!(rebuilt, data);

    let base::InputFile::InputFileBig(raw) = file.into_raw() else { panic!("a big file names inputFileBig") };
    assert_eq!((raw.id, raw.parts), (parts[0].0, 21));
}

/// `invoke_part_on` in transfer.rs: a part answered with a 500 is sent again after a pause, a second for the first,
/// and the upload then lands.
#[tokio::test(start_paused = true)]
async fn a_part_that_fails_with_a_server_error_is_sent_again_after_a_second() {
    let (client, script) = TestBuilder::new().auto_sleep(AutoSleep::new()).scripted();
    let seen = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&seen);
    script.on_call("upload.saveFilePart", move |_| {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            Reply::from(RpcError::new(500, "INTERNAL", None))
        } else {
            Reply::Bool(true)
        }
    });

    let start = tokio::time::Instant::now();
    let file = client.upload_file(Upload::bytes("a.txt", b"hello")).await.unwrap();
    assert_eq!((file.name(), seen.load(Ordering::SeqCst)), ("a.txt", 2), "the same part went again");
    assert_eq!(start.elapsed(), SECOND);
}

/// `MAX_SERVER_ERRORS` and `FIRST_SERVER_ERROR_WAIT` in transfer.rs, as the `RetryPolicy` docs say: six server
/// errors are waited out for 1, 2, 4, 8, 16 and 32 s, and the seventh failure is the transfer's.
#[tokio::test(start_paused = true)]
async fn a_part_that_keeps_failing_with_server_errors_gives_up_after_sixty_three_seconds() {
    let (client, script) = TestBuilder::new().auto_sleep(AutoSleep::new()).scripted();
    let seen = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&seen);
    script.on_call("upload.saveFilePart", move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Reply::from(RpcError::new(500, "INTERNAL", None))
    });

    let start = tokio::time::Instant::now();
    let error = client.upload_file(Upload::bytes("a.txt", b"hello")).await.unwrap_err();
    assert!(matches!(&error, Error::Rpc(e) if e.code == 500), "{error}");
    assert_eq!(seen.load(Ordering::SeqCst), 7, "sent once and six times again");
    assert_eq!(start.elapsed(), Duration::from_secs(63));
}

/// The `RetryPolicy` docs with `MAX_TIMEOUTS` in transfer.rs: a part that times out goes twice more, then the
/// transfer fails with the timeout.
#[tokio::test(start_paused = true)]
async fn a_part_that_times_out_goes_twice_more_and_then_fails_the_transfer() {
    let (client, script) = TestBuilder::new().auto_sleep(AutoSleep::new()).scripted();
    let seen = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&seen);
    script.on_call("upload.saveFilePart", move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Reply::Error(Error::Timeout)
    });

    let error = client.upload_file(Upload::bytes("a.txt", b"hello")).await.unwrap_err();
    assert!(matches!(error, Error::Timeout), "{error}");
    assert_eq!(seen.load(Ordering::SeqCst), 3);
}

/// A file of unknown size is asked for in 1 MiB chunks, offsets that are multiples of it, and the first short
/// chunk ends it: no request comes after the short chunk. `upload.getFile` takes no more than 1 MiB,
/// from one block of 1 MiB.
#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn a_download_asks_for_aligned_chunks_and_a_short_one_ends_it() {
    use std::sync::Mutex;

    use vaegram::raw::{Serializable, base, types};

    let (client, script) = TestBuilder::new().scripted();
    script.auto_reply(true);
    let data: Vec<u8> = (0..CHUNK + 100).map(|i| i as u8).collect();
    // A file id carries no size, so the download runs until a chunk comes back short.
    let sent = client.send_document(42, Upload::bytes("a.bin", &data)).await.unwrap();
    let file_id = sent.document().expect("a document").file_id.clone();

    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    let source = Arc::new(data.clone());
    script.on_call("upload.getFile", move |call| {
        let body = call.body();
        let n = body.len();
        // offset:long limit:int close upload.getFile.
        let offset = i64::from_le_bytes(body[n - 12..n - 4].try_into().unwrap());
        let limit = u32::from_le_bytes(body[n - 4..].try_into().unwrap()) as usize;
        log.lock().unwrap().push((offset, limit));
        let (from, to) = (offset as usize, (offset as usize + limit).min(source.len()));
        let bytes = source[from..to].to_vec();
        let file = types::upload::File { r#type: base::storage::FileType::FilePartial, mtime: 0, bytes };
        Reply::Raw(base::upload::File::File(Box::new(file)).to_bytes())
    });

    let got = client.download_media(&file_id).await.unwrap();
    assert_eq!(got, data);
    assert_eq!(*asked.lock().unwrap(), [(0, CHUNK), (CHUNK as i64, CHUNK)]);
}

/// `from_cdn` in download_media.rs: when the CDN a chunk is redirected to can't be reached, the file's own DC serves
/// that chunk and every later one, so the download still lands.
#[cfg(feature = "unstable-raw")]
#[tokio::test]
async fn a_download_redirected_to_an_unreachable_cdn_goes_on_from_the_master_dc() {
    use std::sync::Mutex;

    use vaegram::raw::{Serializable, base, types};

    let (client, script) = TestBuilder::new().scripted();
    script.auto_reply(true);
    let data: Vec<u8> = (0..CHUNK + 100).map(|i| i as u8).collect();
    let sent = client.send_document(42, Upload::bytes("a.bin", &data)).await.unwrap();
    let file_id = sent.document().expect("a document").file_id.clone();

    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    let source = Arc::new(data.clone());
    let answered = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&answered);
    script.on_call("upload.getFile", move |call| {
        let body = call.body();
        let n = body.len();
        let offset = i64::from_le_bytes(body[n - 12..n - 4].try_into().unwrap());
        let limit = u32::from_le_bytes(body[n - 4..].try_into().unwrap()) as usize;
        log.lock().unwrap().push(offset);
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            // No CDN key names this DC, so no CDN connection is opened and the master DC serves the chunk.
            let redirect = types::upload::FileCdnRedirect {
                dc_id: 999,
                file_token: vec![1, 2, 3],
                encryption_key: vec![0; 32],
                encryption_iv: vec![0; 16],
                file_hashes: Vec::new(),
            };
            return Reply::Raw(base::upload::File::FileCdnRedirect(Box::new(redirect)).to_bytes());
        }
        let (from, to) = (offset as usize, (offset as usize + limit).min(source.len()));
        let bytes = source[from..to].to_vec();
        let file = types::upload::File { r#type: base::storage::FileType::FilePartial, mtime: 0, bytes };
        Reply::Raw(base::upload::File::File(Box::new(file)).to_bytes())
    });

    let got = client.download_media(&file_id).await.unwrap();
    assert_eq!(got, data);
    assert_eq!(*asked.lock().unwrap(), [0, 0, CHUNK as i64]);
}
