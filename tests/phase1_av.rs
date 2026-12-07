//! Phase 1（ISOBMFF）の CLI・データモデルのケース。
//!
//! 合成フィクスチャだけを使う（実サンプルは未提供のため、実物での検証は行わない）。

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
            "fast-meta-phase1-av-{}-{id}",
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

fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn ftyp(major_brand: &[u8; 4]) -> Vec<u8> {
    let mut payload = major_brand.to_vec();
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(major_brand);
    atom(b"ftyp", &payload)
}

fn hdlr() -> Vec<u8> {
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(b"mdir");
    payload.extend_from_slice(b"appl");
    payload.extend_from_slice(&[0u8; 9]);
    payload.extend_from_slice(b"\0");
    atom(b"hdlr", &payload)
}

fn keys_atom(names: &[&str]) -> Vec<u8> {
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&(names.len() as u32).to_be_bytes());
    for name in names {
        let mut entry = vec![0u8; 4];
        entry.extend_from_slice(b"mdta");
        entry.extend_from_slice(name.as_bytes());
        let size = entry.len() as u32;
        entry[0..4].copy_from_slice(&size.to_be_bytes());
        payload.extend_from_slice(&entry);
    }
    atom(b"keys", &payload)
}

fn data_atom(value: &[u8]) -> Vec<u8> {
    let mut payload = 1u32.to_be_bytes().to_vec();
    payload.extend_from_slice(&0u16.to_be_bytes());
    payload.extend_from_slice(&0u16.to_be_bytes());
    payload.extend_from_slice(value);
    atom(b"data", &payload)
}

fn mdta_item(index: u32, value: &[u8]) -> Vec<u8> {
    atom(&index.to_be_bytes(), &data_atom(value))
}

fn mdta_meta(keys: &[&str], items: Vec<Vec<u8>>) -> Vec<u8> {
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&hdlr());
    payload.extend_from_slice(&keys_atom(keys));
    let mut ilst = Vec::new();
    for item in items {
        ilst.extend_from_slice(&item);
    }
    payload.extend_from_slice(&atom(b"ilst", &ilst));
    atom(b"meta", &payload)
}

fn mp4_with_prompt(brand: &[u8; 4]) -> Vec<u8> {
    let moov = atom(
        b"moov",
        &atom(
            b"udta",
            &mdta_meta(
                &["prompt", "workflow"],
                vec![
                    mdta_item(1, b"a cat"),
                    mdta_item(2, br#"{"nodes":[]}"#),
                ],
            ),
        ),
    );
    let mut file = ftyp(brand);
    file.extend_from_slice(&atom(b"mdat", b"ordered after the header"));
    file.extend_from_slice(&moov);
    file
}

/// 主経路が壊れ、`moov` シグネチャ探索で回収するファイル。
fn mp4_requiring_fallback() -> Vec<u8> {
    let moov = atom(
        b"moov",
        &atom(
            b"udta",
            &mdta_meta(&["prompt"], vec![mdta_item(1, b"recovered prompt")]),
        ),
    );
    let mut file = ftyp(b"isom");
    file.extend_from_slice(&4u32.to_be_bytes());
    file.extend_from_slice(b"junk");
    file.extend_from_slice(&atom(b"mdat", b"media"));
    file.extend_from_slice(&moov);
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
fn cli_prints_mp4_records_and_no_incomplete_line_for_a_structural_scan() {
    let fixture = TempFixture::new("mp4", &mp4_with_prompt(b"isom"));
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== MP4 File: <fixture> ===\n--- prompt ---\na cat\n--- workflow ---\n{\"nodes\":[]}\n"
    );
    assert!(!stdout.contains("(Scan incomplete"));
}

#[test]
fn cli_prints_the_incomplete_line_last_when_the_scan_is_unresolved() {
    let fixture = TempFixture::new("mp4", &mp4_requiring_fallback());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== MP4 File: <fixture> ===\n--- prompt ---\nrecovered prompt\n(Scan incomplete: structure-unresolved)\n"
    );
}

#[test]
fn cli_uses_the_reported_format_for_the_heading() {
    let fixture = TempFixture::new("mov", &mp4_with_prompt(b"qt  "));
    let (stdout, _) = run_cli(&fixture.path);
    assert!(stdout.starts_with("=== MOV File: "), "{stdout}");

    let fixture = TempFixture::new("m4a", &mp4_with_prompt(b"M4A "));
    let (stdout, _) = run_cli(&fixture.path);
    assert!(stdout.starts_with("=== M4A File: "), "{stdout}");
}

#[test]
fn cli_reports_no_metadata_for_an_empty_mp4_without_an_incomplete_line() {
    let mut file = ftyp(b"isom");
    file.extend_from_slice(&atom(b"mdat", b"no metadata"));
    let fixture = TempFixture::new("mp4", &file);
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== MP4 File: <fixture> ===\n(No metadata detected)\n"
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
fn scan_file_reports_completion_for_images_and_complete_av_scans() {
    let png = TempFixture::new("png", &png_with_text("parameters", "a prompt"));
    let mut sink = CollectSink::default();
    let outcome = scan_file(&png.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Png));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(outcome.incomplete_reason, None);
    assert!(outcome.is_complete());

    let mp4 = TempFixture::new("mp4", &mp4_with_prompt(b"isom"));
    let mut sink = CollectSink::default();
    let outcome = scan_file(&mp4.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Mp4));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(outcome.incomplete_reason, None);
    assert_eq!(outcome.record_count, 2);
    assert_eq!(sink.records[0].0, Source::Mp4Meta);
    assert_eq!(sink.records[0].3.as_deref(), Some("prompt"));
}

#[test]
fn scan_file_reports_incomplete_for_recovered_av_scans() {
    let mp4 = TempFixture::new("mp4", &mp4_requiring_fallback());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&mp4.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.completion, ScanCompletion::Incomplete);
    assert_eq!(
        outcome.incomplete_reason,
        Some(ScanIncompleteReason::StructureUnresolved)
    );
    assert_eq!(
        outcome.incomplete_reason.map(ScanIncompleteReason::as_str),
        Some("structure-unresolved")
    );
    assert_eq!(outcome.record_count, 1);
    assert!(sink.records[0]
        .4
        .as_deref()
        .is_some_and(|detail| detail.contains("av-fallback-unproven")));
}

#[test]
fn scan_file_reports_the_audio_brand_as_m4a() {
    let m4a = TempFixture::new("m4a", &mp4_with_prompt(b"M4A "));
    let mut sink = CollectSink::default();
    let outcome = scan_file(&m4a.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::M4a));
    assert_eq!(outcome.record_count, 2);
}

#[test]
fn incomplete_reason_constants_are_fixed() {
    assert_eq!(
        ScanIncompleteReason::StructureUnresolved.as_str(),
        "structure-unresolved"
    );
    assert_eq!(ScanIncompleteReason::LimitReached.as_str(), "limit-reached");
    assert_eq!(
        ScanIncompleteReason::FallbackNotFound.as_str(),
        "fallback-failed"
    );
}

#[test]
fn av_key_roles_are_available_from_the_library() {
    use fast_meta::av_keys::{role_of, role_of_ignore_ascii_case, AvKeyRole};
    assert_eq!(role_of("prompt"), AvKeyRole::Generation);
    assert_eq!(role_of("workflow"), AvKeyRole::Workflow);
    assert_eq!(role_of("encoder"), AvKeyRole::Ancillary);
    assert_eq!(role_of("not_registered"), AvKeyRole::Unregistered);
    // Vorbis comment / Matroska Tags 用の照合だけが大文字小文字を区別しない。
    assert_eq!(role_of("PROMPT"), AvKeyRole::Unregistered);
    assert_eq!(
        role_of_ignore_ascii_case("PROMPT"),
        AvKeyRole::Generation
    );
}
