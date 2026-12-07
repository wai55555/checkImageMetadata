//! Phase 4（Ogg Opus/Vorbis ＋ MP3 ID3v2）の CLI・データモデルのケース。
//!
//! 合成フィクスチャだけを使う（SaveAudioAdvanced の MP3 実物は未提供のため、
//! 実物での検証は行わない）。

use flate2::write::ZlibEncoder;
use flate2::Compression;
use fast_meta::{
    scan_file, Format, RecordSink, RecordView, ScanCompletion, ScanIncompleteReason, ScanOptions,
    Source,
};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);

struct TempFixture {
    dir: PathBuf,
    path: PathBuf,
}

impl TempFixture {
    fn new(extension: &str, bytes: &[u8]) -> Self {
        let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fast-meta-phase4-av-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temporary fixture directory");
        let path = dir.join(format!("fixture.{extension}"));
        fs::write(&path, bytes).expect("write temporary fixture");
        Self { dir, path }
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

// ---- Ogg フィクスチャ ----

fn lacing_for(length: usize) -> Vec<u8> {
    let mut values = Vec::new();
    let mut rest = length;
    loop {
        if rest >= 255 {
            values.push(255);
            rest -= 255;
            if rest == 0 {
                values.push(0);
                break;
            }
        } else {
            values.push(rest as u8);
            break;
        }
    }
    values
}

fn page(serial: u32, header_type: u8, lacing: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"OggS");
    out.push(0);
    out.push(header_type);
    out.extend_from_slice(&[0u8; 8]);
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&[0u8; 4]);
    out.push(lacing.len() as u8);
    out.extend_from_slice(lacing);
    out.extend_from_slice(body);
    out
}

fn packet_page(serial: u32, header_type: u8, packets: &[&[u8]]) -> Vec<u8> {
    let mut lacing = Vec::new();
    let mut body = Vec::new();
    for packet in packets {
        lacing.extend_from_slice(&lacing_for(packet.len()));
        body.extend_from_slice(packet);
    }
    page(serial, header_type, &lacing, &body)
}

fn comment_payload(vendor: &str, entries: &[&str]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    payload.extend_from_slice(vendor.as_bytes());
    payload.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for entry in entries {
        payload.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        payload.extend_from_slice(entry.as_bytes());
    }
    payload
}

fn opus_file(vendor: &str, entries: &[&str]) -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend_from_slice(&[1, 2, 0x38, 1, 0x80, 0xBB, 0, 0, 0, 0, 0]);
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&comment_payload(vendor, entries));
    let mut file = packet_page(0x1000, 0x02, &[&head]);
    file.extend_from_slice(&packet_page(0x1000, 0, &[&tags]));
    file.extend_from_slice(&packet_page(0x1000, 0x04, &[&[0u8; 8]]));
    file
}

fn vorbis_file(vendor: &str, entries: &[&str]) -> Vec<u8> {
    let mut id = vec![0x01];
    id.extend_from_slice(b"vorbis");
    id.extend_from_slice(&[0u8; 23]);
    let mut comment = vec![0x03];
    comment.extend_from_slice(b"vorbis");
    comment.extend_from_slice(&comment_payload(vendor, entries));
    let mut file = packet_page(0x2000, 0x02, &[&id]);
    file.extend_from_slice(&packet_page(0x2000, 0, &[&comment]));
    file.extend_from_slice(&packet_page(0x2000, 0x04, &[&[0u8; 8]]));
    file
}

// ---- MP3 フィクスチャ ----

fn synchsafe(value: usize) -> [u8; 4] {
    [
        ((value >> 21) & 0x7F) as u8,
        ((value >> 14) & 0x7F) as u8,
        ((value >> 7) & 0x7F) as u8,
        (value & 0x7F) as u8,
    ]
}

fn id3_frame(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(payload);
    out
}

fn id3_tag(major: u8, frames: &[u8]) -> Vec<u8> {
    let mut out = b"ID3".to_vec();
    out.push(major);
    out.push(0);
    out.push(0);
    out.extend_from_slice(&synchsafe(frames.len()));
    out.extend_from_slice(frames);
    out
}

fn txxx(description: &str, value: &str) -> Vec<u8> {
    let mut payload = vec![3u8];
    payload.extend_from_slice(description.as_bytes());
    payload.push(0);
    payload.extend_from_slice(value.as_bytes());
    id3_frame(b"TXXX", &payload)
}

fn mp3_file() -> Vec<u8> {
    let frames = [
        id3_frame(b"TIT2", &{
            let mut payload = vec![3u8];
            payload.extend_from_slice(b"a song");
            payload
        }),
        txxx("prompt", "an mp3 prompt"),
        txxx("workflow", "{}"),
    ]
    .concat();
    let mut file = id3_tag(3, &frames);
    // 音声フレーム風のバイト列（読まない）。
    file.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00, 0x11, 0x22]);
    file
}

/// タグを持たない MPEG 音声（フレーム同期のみ）。
fn raw_mp3() -> Vec<u8> {
    let mut file = vec![0xFF, 0xFB, 0x90, 0x00];
    file.extend_from_slice(&[0u8; 400]);
    file
}

fn png_with_text(keyword: &str, text: &str) -> Vec<u8> {
    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32fast::hash(&out[4..]).to_be_bytes());
        out
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png.extend_from_slice(&chunk(b"IHDR", &ihdr));
    let mut data = keyword.as_bytes().to_vec();
    data.push(0);
    data.extend_from_slice(text.as_bytes());
    png.extend_from_slice(&chunk(b"tEXt", &data));
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&[0, 0, 0, 0, 0]).unwrap();
    png.extend_from_slice(&chunk(b"IDAT", &encoder.finish().unwrap()));
    png.extend_from_slice(&chunk(b"IEND", &[]));
    png
}

fn run_cli(path: &PathBuf) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_fast_meta"))
        .arg(path)
        .output()
        .expect("run fast_meta");
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[derive(Default)]
struct CollectSink {
    records: Vec<(Source, String, String, Option<String>, Option<String>)>,
}

impl RecordSink for CollectSink {
    fn on_record(&mut self, record: &RecordView<'_>) {
        self.records.push((
            record.source,
            record.label.to_string(),
            record.body.to_string(),
            record.keyword.as_ref().map(ToString::to_string),
            record.detail.as_ref().map(ToString::to_string),
        ));
    }
}

// ---- CLI ----

#[test]
fn cli_prints_opus_records_with_the_stream_detail() {
    let fixture = TempFixture::new(
        "opus",
        &opus_file("Lavf62.12.102", &["prompt=a cat", "workflow={}"]),
    );
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== Opus File: <fixture> ===\n--- vendor ---\nLavf62.12.102\n--- prompt ---\na cat\n--- workflow ---\n{}\n"
    );
    assert!(!stdout.contains("(Scan incomplete"));
}

#[test]
fn cli_prints_vorbis_records() {
    let fixture = TempFixture::new(
        "ogg",
        &vorbis_file("Lavf62.12.102", &["prompt=a vorbis prompt"]),
    );
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== Vorbis File: <fixture> ===\n--- vendor ---\nLavf62.12.102\n--- prompt ---\na vorbis prompt\n"
    );
}

#[test]
fn cli_prints_mp3_records() {
    let fixture = TempFixture::new("mp3", &mp3_file());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== MP3 File: <fixture> ===\n--- Title ---\na song\n--- prompt ---\nan mp3 prompt\n--- workflow ---\n{}\n"
    );
    assert!(!stdout.contains("(Scan incomplete"));
}

#[test]
fn cli_reports_an_incomplete_opus_scan() {
    // OpusHead の後で切れており、コメントに到達できない。
    let mut file = packet_page(0x3000, 0x02, &[&{
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, 2, 0x38, 1, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        head
    }]);
    file.extend_from_slice(&[0x4F, 0x67, 0x67, 0x53]);
    let fixture = TempFixture::new("opus", &file);
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert!(
        stdout.ends_with("(Scan incomplete: structure-unresolved)\n"),
        "{stdout}"
    );
}

#[test]
fn cli_reports_an_incomplete_scan_for_a_non_conforming_v24_tag() {
    // 2.4 タグだがフレームサイズが通常バイナリ（128 バイト以上のフレームで差が出る）。
    let long = "n".repeat(200);
    let mut payload = vec![3u8];
    payload.extend_from_slice(long.as_bytes());
    let mut frame = b"TIT2".to_vec();
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&payload);
    let fixture = TempFixture::new("mp3", &{
        let mut file = id3_tag(4, &frame);
        file.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        file
    });
    let (stdout, _) = run_cli(&fixture.path);
    assert!(stdout.contains(&long), "{stdout}");
    assert!(
        stdout.ends_with("(Scan incomplete: structure-unresolved)\n"),
        "{stdout}"
    );
}

#[test]
fn cli_reports_no_metadata_for_a_raw_mp3() {
    let fixture = TempFixture::new("mp3", &raw_mp3());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== MP3 File: <fixture> ===\n(No metadata detected)\n"
    );
}

#[test]
fn cli_keeps_image_output_free_of_the_incomplete_line() {
    let fixture = TempFixture::new("png", &png_with_text("parameters", "a prompt"));
    let (stdout, _) = run_cli(&fixture.path);
    assert!(stdout.starts_with("=== PNG File: "), "{stdout}");
    assert!(!stdout.contains("(Scan incomplete"), "{stdout}");
}

// ---- データモデル ----

#[test]
fn scan_file_reports_opus_and_vorbis_formats() {
    let opus = TempFixture::new("opus", &opus_file("vendor", &["prompt=x"]));
    let mut sink = CollectSink::default();
    let outcome = scan_file(&opus.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Opus));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(sink.records[0].0, Source::OggComment);
    assert_eq!(sink.records[0].4.as_deref(), Some("stream=0"));

    let vorbis = TempFixture::new("ogg", &vorbis_file("vendor", &["prompt=x"]));
    let mut sink = CollectSink::default();
    let outcome = scan_file(&vorbis.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Vorbis));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
}

#[test]
fn scan_file_reports_mp3_and_keeps_the_txxx_keys() {
    let fixture = TempFixture::new("mp3", &mp3_file());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Mp3));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(outcome.record_count, 3);
    assert!(sink.records.iter().all(|record| record.0 == Source::Id3));
    assert_eq!(sink.records[1].3.as_deref(), Some("prompt"));
    assert_eq!(sink.records[2].3.as_deref(), Some("workflow"));
}

#[test]
fn scan_file_reports_an_incomplete_opus_scan_as_incomplete() {
    let mut file = packet_page(0x4000, 0x02, &[&{
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, 2, 0x38, 1, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        head
    }]);
    file.extend_from_slice(b"NOTOGGS");
    let fixture = TempFixture::new("opus", &file);
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Opus));
    assert_eq!(outcome.completion, ScanCompletion::Incomplete);
    assert_eq!(
        outcome.incomplete_reason,
        Some(ScanIncompleteReason::StructureUnresolved)
    );
}

#[test]
fn scan_file_does_not_report_a_non_ogg_file_as_opus() {
    let fixture = TempFixture::new("bin", b"OggS not really an ogg stream");
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, None);
    assert!(sink.records.is_empty());
}

#[test]
fn scan_file_does_not_treat_arbitrary_bytes_as_mp3() {
    let fixture = TempFixture::new("bin", b"this is not an audio file at all");
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, None);
    assert!(sink.records.is_empty());
}

#[test]
fn scan_file_keeps_images_complete() {
    let fixture = TempFixture::new("png", &png_with_text("parameters", "a prompt"));
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Png));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
}

#[test]
fn ordinary_music_mp3_does_not_gain_keys_that_are_not_stored() {
    let frames = [
        id3_frame(b"TIT2", &{
            let mut payload = vec![0u8];
            payload.extend_from_slice(b"a song");
            payload
        }),
        id3_frame(b"TPE1", &{
            let mut payload = vec![0u8];
            payload.extend_from_slice(b"someone");
            payload
        }),
        id3_frame(b"TALB", &{
            let mut payload = vec![0u8];
            payload.extend_from_slice(b"an album");
            payload
        }),
        id3_frame(b"TYER", &{
            let mut payload = vec![0u8];
            payload.extend_from_slice(b"2024");
            payload
        }),
    ]
    .concat();
    let mut file = id3_tag(3, &frames);
    file.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
    let fixture = TempFixture::new("mp3", &file);

    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Mp3));
    let keywords: Vec<Option<&str>> = sink
        .records
        .iter()
        .map(|record| record.3.as_deref())
        .collect();
    assert_eq!(
        keywords,
        [Some("TIT2"), Some("TPE1"), Some("TALB"), Some("TYER")]
    );
    assert!(
        !sink
            .records
            .iter()
            .any(|record| matches!(record.3.as_deref(), Some("prompt") | Some("workflow"))),
        "records: {:?}",
        sink.records
    );
}

#[test]
fn ordinary_music_opus_does_not_gain_keys_that_are_not_stored() {
    let fixture = TempFixture::new(
        "opus",
        &opus_file(
            "Lavf62.12.102",
            &["TITLE=a song", "ARTIST=someone", "encoder=Lavc60.31.102 libopus"],
        ),
    );
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Opus));
    let keywords: Vec<Option<&str>> = sink
        .records
        .iter()
        .map(|record| record.3.as_deref())
        .collect();
    assert_eq!(
        keywords,
        [
            Some("vendor"),
            Some("TITLE"),
            Some("ARTIST"),
            Some("encoder")
        ]
    );
    assert!(!sink
        .records
        .iter()
        .any(|record| matches!(record.3.as_deref(), Some("prompt") | Some("workflow"))));
}
