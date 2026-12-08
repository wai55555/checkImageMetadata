//! Phase 3（FLAC ＋ Vorbis comment）の CLI・データモデルのケース。
//!
//! 合成フィクスチャだけを使う（公開サンプルを取得できなかったため、実物での
//! 検証は行わない）。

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
            "fast-meta-phase3-av-{}-{id}",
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

// ---- 合成フィクスチャ ----

fn block(kind: u8, payload: &[u8], is_last: bool) -> Vec<u8> {
    let flags = if is_last { 0x80 | kind } else { kind };
    let length = payload.len();
    let mut out = vec![
        flags,
        ((length >> 16) & 0xFF) as u8,
        ((length >> 8) & 0xFF) as u8,
        (length & 0xFF) as u8,
    ];
    out.extend_from_slice(payload);
    out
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

fn flac(blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"fLaC".to_vec();
    for block in blocks {
        out.extend_from_slice(block);
    }
    out
}

fn flac_with_comments(vendor: &str, entries: &[&str]) -> Vec<u8> {
    flac(&[
        block(0, &[0u8; 34], false),
        block(4, &comment_payload(vendor, entries), true),
    ])
}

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

fn id3_tag(frames: &[u8]) -> Vec<u8> {
    let mut out = b"ID3\x03\x00\x00".to_vec();
    out.extend_from_slice(&synchsafe(frames.len()));
    out.extend_from_slice(frames);
    out
}

/// ID3v2.3 タグを前置した FLAC。
fn flac_with_prefixed_id3() -> Vec<u8> {
    let mut txxx = vec![3u8];
    txxx.extend_from_slice(b"prompt");
    txxx.push(0);
    txxx.extend_from_slice(b"a prefixed prompt");
    let frames = [
        id3_frame(b"TIT2", &[3, b'p', b'r', b'e', b'f', b'i', b'x', b'e', b'd']),
        id3_frame(b"TXXX", &txxx),
    ]
    .concat();
    let mut file = id3_tag(&frames);
    file.extend_from_slice(&flac_with_comments("Lavf61.7.100", &["workflow={}"]));
    file
}

/// タグサイズが壊れた ID3 を前置した FLAC（復旧経路）。
fn flac_with_broken_id3_size() -> Vec<u8> {
    let mut file = b"ID3\x03\x00\x00\x80\x00\x00\x00".to_vec();
    file.extend_from_slice(&[0u8; 32]);
    file.extend_from_slice(&flac_with_comments("vendor", &["prompt=recovered"]));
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
fn cli_prints_flac_records_without_an_incomplete_line() {
    let fixture = TempFixture::new(
        "flac",
        &flac_with_comments("Lavf61.7.100", &["prompt=a cat", "workflow={}"]),
    );
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== FLAC File: <fixture> ===\n--- vendor ---\nLavf61.7.100\n--- prompt ---\na cat\n--- workflow ---\n{}\n"
    );
    assert!(!stdout.contains("(Scan incomplete"));
}

#[test]
fn cli_prints_the_incomplete_line_for_a_recovered_scan() {
    let fixture = TempFixture::new("flac", &flac_with_broken_id3_size());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== FLAC File: <fixture> ===\n--- vendor ---\nvendor\n--- prompt ---\nrecovered\n(Scan incomplete: structure-unresolved)\n"
    );
}

#[test]
fn cli_prints_prefixed_id3_and_vorbis_records_together() {
    let fixture = TempFixture::new("flac", &flac_with_prefixed_id3());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert!(stdout.starts_with("=== FLAC File: <fixture> ===\n"), "{stdout}");
    assert!(stdout.contains("--- Title ---\nprefixed\n"), "{stdout}");
    assert!(stdout.contains("--- prompt ---\na prefixed prompt\n"), "{stdout}");
    assert!(stdout.contains("--- workflow ---\n{}"), "{stdout}");
    assert!(!stdout.contains("(Scan incomplete"), "{stdout}");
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
fn scan_file_reports_flac_with_completion() {
    let fixture = TempFixture::new(
        "flac",
        &flac_with_comments("vendor", &["PROMPT=upper case key"]),
    );
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Flac));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(outcome.incomplete_reason, None);
    assert_eq!(outcome.record_count, 2);
    assert_eq!(sink.records[0].0, Source::FlacComment);
    assert_eq!(sink.records[1].0, Source::FlacComment);
    assert_eq!(sink.records[1].1, "prompt");
    assert_eq!(sink.records[1].3.as_deref(), Some("PROMPT"));
}

#[test]
fn scan_file_keeps_the_prefixed_id3_records() {
    let fixture = TempFixture::new("flac", &flac_with_prefixed_id3());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Flac));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(sink.records[0].0, Source::Id3);
    assert_eq!(sink.records[1].0, Source::Id3);
    assert_eq!(sink.records[1].3.as_deref(), Some("prompt"));
    assert!(sink.records.iter().any(|record| record.0 == Source::FlacComment));
}

#[test]
fn scan_file_reports_incomplete_for_a_recovered_flac() {
    let fixture = TempFixture::new("flac", &flac_with_broken_id3_size());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.completion, ScanCompletion::Incomplete);
    assert_eq!(
        outcome.incomplete_reason,
        Some(ScanIncompleteReason::StructureUnresolved)
    );
    assert!(sink
        .records
        .iter()
        .any(|record| record.4.as_deref().is_some_and(|detail| detail
            .contains("av-fallback-unproven"))));
}

#[test]
fn scan_file_does_not_treat_a_plain_id3_file_as_flac() {
    // ID3 タグ付きでも `fLaC` が続かないファイルは FLAC ではない（MP3 として扱う）。
    let mut file = id3_tag(&id3_frame(b"TIT2", &[3, b'x']));
    file.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
    let fixture = TempFixture::new("mp3", &file);
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Mp3));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(sink.records.len(), 1);
    assert_eq!(sink.records[0].0, Source::Id3);
}
