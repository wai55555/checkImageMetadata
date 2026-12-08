//! Phase 5（WAV RIFF ＋ AIFF ID3）の CLI・データモデルのケース。
//!
//! 合成フィクスチャだけを使う（WAV セーバーの実物は未提供のため、実物での検証は
//! 行わない）。WAV の生成キー（`prompt` / `workflow`）は実物で確認できていない。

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
            "fast-meta-phase5-av-{}-{id}",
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

// ---- フィクスチャ ----

fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    out
}

fn riff(magic: &[u8; 4], form: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
    let mut body = form.to_vec();
    for chunk in chunks {
        body.extend_from_slice(chunk);
    }
    let mut out = magic.to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn info_payload(entries: &[(&[u8; 4], &str)]) -> Vec<u8> {
    let mut payload = b"INFO".to_vec();
    for (id, value) in entries {
        payload.extend_from_slice(&chunk(id, value.as_bytes()));
    }
    payload
}

fn wav(chunks: &[Vec<u8>]) -> Vec<u8> {
    riff(b"RIFF", b"WAVE", chunks)
}

fn bext_payload(description: &str, coding_history: &str) -> Vec<u8> {
    let mut payload = vec![0u8; 602];
    payload[..description.len()].copy_from_slice(description.as_bytes());
    payload.extend_from_slice(coding_history.as_bytes());
    payload
}

fn id3_tag(frames: &[u8]) -> Vec<u8> {
    let size = frames.len();
    let mut out = b"ID3\x03\x00\x00".to_vec();
    out.extend_from_slice(&[
        ((size >> 21) & 0x7F) as u8,
        ((size >> 14) & 0x7F) as u8,
        ((size >> 7) & 0x7F) as u8,
        (size & 0x7F) as u8,
    ]);
    out.extend_from_slice(frames);
    out
}

fn txxx(description: &str, value: &str) -> Vec<u8> {
    let mut payload = vec![3u8];
    payload.extend_from_slice(description.as_bytes());
    payload.push(0);
    payload.extend_from_slice(value.as_bytes());
    let mut frame = b"TXXX".to_vec();
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&payload);
    frame
}

/// ffmpeg 経路の WAV に相当する形（LIST INFO の INAM と ISFT のみ）。
fn ffmpeg_like_wav() -> Vec<u8> {
    wav(&[
        chunk(b"fmt ", &[0u8; 16]),
        chunk(
            b"LIST",
            &info_payload(&[(b"INAM", "a song"), (b"ISFT", "Lavf60.16.100")]),
        ),
        chunk(b"data", &[0u8; 64]),
    ])
}

fn wav_with_id3() -> Vec<u8> {
    wav(&[
        chunk(b"fmt ", &[0u8; 16]),
        chunk(b"data", &[0u8; 32]),
        chunk(b"id3 ", &id3_tag(&txxx("prompt", "a wav prompt"))),
    ])
}

fn chunk_be(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    out
}

fn aiff_with_id3() -> Vec<u8> {
    let mut body = b"AIFF".to_vec();
    body.extend_from_slice(&chunk_be(b"NAME", b"aiff name"));
    body.extend_from_slice(&chunk_be(
        b"ID3 ",
        &id3_tag(&txxx("prompt", "an aiff prompt")),
    ));
    body.extend_from_slice(&chunk_be(b"SSND", &[0u8; 8]));
    let mut out = b"FORM".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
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
fn cli_prints_wav_records_without_an_incomplete_line() {
    let fixture = TempFixture::new("wav", &ffmpeg_like_wav());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== WAV File: <fixture> ===\n--- Title ---\na song\n--- Encoder ---\nLavf60.16.100\n"
    );
    assert!(!stdout.contains("(Scan incomplete"));
}

#[test]
fn cli_prints_aiff_records_from_the_id3_chunk() {
    let fixture = TempFixture::new("aiff", &aiff_with_id3());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== AIFF File: <fixture> ===\n--- prompt ---\nan aiff prompt\n"
    );
}

#[test]
fn cli_reports_an_incomplete_wav_scan() {
    // サイズ欄が 0xFFFFFFFF で ds64 テーブルにも無い LIST チャンク。
    let payload = info_payload(&[(b"INAM", "unreachable")]);
    let mut file = riff(
        b"RF64",
        b"WAVE",
        &[chunk(b"ds64", &{
            let mut ds64 = Vec::new();
            ds64.extend_from_slice(&0u64.to_le_bytes());
            ds64.extend_from_slice(&0u64.to_le_bytes());
            ds64.extend_from_slice(&0u64.to_le_bytes());
            ds64.extend_from_slice(&0u32.to_le_bytes());
            ds64
        })],
    );
    file.extend_from_slice(b"LIST");
    file.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    file.extend_from_slice(&payload);
    let fixture = TempFixture::new("wav", &file);
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== WAV File: <fixture> ===\n(No metadata detected)\n(Scan incomplete: structure-unresolved)\n"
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
fn scan_file_reports_wav_and_aiff_formats() {
    let wav = TempFixture::new("wav", &ffmpeg_like_wav());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&wav.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Wav));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(outcome.record_count, 2);
    assert!(sink.records.iter().all(|record| record.0 == Source::RiffInfo));
    assert_eq!(sink.records[0].4.as_deref(), Some("riff-info"));

    let aiff = TempFixture::new("aiff", &aiff_with_id3());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&aiff.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Aiff));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(sink.records[0].0, Source::Id3);
}

#[test]
fn scan_file_reports_bext_records() {
    let file = wav(&[chunk(
        b"bext",
        &bext_payload("a broadcast description", "A=PCM,F=48000"),
    )]);
    let fixture = TempFixture::new("wav", &file);
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.record_count, 2);
    assert_eq!(sink.records[0].2, "a broadcast description");
    assert_eq!(sink.records[0].4.as_deref(), Some("riff-bext"));
    assert_eq!(sink.records[1].2, "A=PCM,F=48000");
}

#[test]
fn scan_file_reads_the_id3_chunk_of_a_wav() {
    let fixture = TempFixture::new("wav", &wav_with_id3());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Wav));
    assert_eq!(outcome.record_count, 1);
    assert_eq!(sink.records[0].0, Source::Id3);
    assert_eq!(sink.records[0].3.as_deref(), Some("prompt"));
}

#[test]
fn scan_file_rejects_avi() {
    let file = riff(
        b"RIFF",
        b"AVI ",
        &[chunk(b"LIST", &info_payload(&[(b"INAM", "an avi title")]))],
    );
    let fixture = TempFixture::new("avi", &file);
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
    assert_eq!(outcome.incomplete_reason, None);
}

#[test]
fn scan_file_reports_incomplete_when_an_info_list_is_truncated() {
    let mut payload = info_payload(&[(b"INAM", "a title")]);
    payload.truncate(payload.len() - 3);
    let file = wav(&[chunk(b"LIST", &payload)]);
    let fixture = TempFixture::new("wav", &file);
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.completion, ScanCompletion::Incomplete);
    assert_eq!(
        outcome.incomplete_reason,
        Some(ScanIncompleteReason::StructureUnresolved)
    );
}

#[test]
fn scan_file_does_not_add_generation_keys_to_an_ordinary_music_wav() {
    let fixture = TempFixture::new("wav", &ffmpeg_like_wav());
    let mut sink = CollectSink::default();
    scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert!(!sink
        .records
        .iter()
        .any(|record| matches!(record.3.as_deref(), Some("prompt") | Some("workflow"))));
}
