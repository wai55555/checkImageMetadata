//! Phase 2（Matroska / WebM）の CLI・データモデルのケース。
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
            "fast-meta-phase2-av-{}-{id}",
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

const ID_EBML: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];
const ID_SEGMENT: [u8; 4] = [0x18, 0x53, 0x80, 0x67];
const ID_TAGS: [u8; 4] = [0x12, 0x54, 0xC3, 0x67];
const ID_TAG: [u8; 2] = [0x73, 0x73];
const ID_SIMPLE_TAG: [u8; 2] = [0x67, 0xC8];
const ID_TAG_NAME: [u8; 2] = [0x45, 0xA3];
const ID_TAG_STRING: [u8; 2] = [0x44, 0x87];
const ID_CLUSTER: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];
const ID_TIMECODE: [u8; 1] = [0xE7];
const ID_SIMPLE_BLOCK: [u8; 1] = [0xA3];

fn vint(value: usize) -> Vec<u8> {
    let mut length = 1;
    while length < 8 && value >= (1usize << (7 * length)) - 1 {
        length += 1;
    }
    let mut out = vec![0u8; length];
    let mut rest = value;
    for index in (0..length).rev() {
        out[index] = (rest & 0xFF) as u8;
        rest >>= 8;
    }
    out[0] |= 0x80 >> (length - 1);
    out
}

fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&vint(payload.len()));
    out.extend_from_slice(payload);
    out
}

fn unknown_size_element(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.push(0xFF);
    out.extend_from_slice(payload);
    out
}

fn ebml_header(doctype: &str) -> Vec<u8> {
    let mut payload = element(&[0x42, 0x82], doctype.as_bytes());
    payload.extend_from_slice(&element(&[0x42, 0x87], &[4]));
    payload.extend_from_slice(&element(&[0x42, 0x85], &[2]));
    element(&ID_EBML, &payload)
}

fn simple_tag(name: &str, value: &str) -> Vec<u8> {
    let mut payload = element(&ID_TAG_NAME, name.as_bytes());
    payload.extend_from_slice(&element(&ID_TAG_STRING, value.as_bytes()));
    element(&ID_SIMPLE_TAG, &payload)
}

fn tags(tag_list: &[u8]) -> Vec<u8> {
    element(&ID_TAGS, &element(&ID_TAG, tag_list))
}

fn webm(doctype: &str, segment_children: &[u8]) -> Vec<u8> {
    let mut file = ebml_header(doctype);
    file.extend_from_slice(&element(&ID_SEGMENT, segment_children));
    file
}

fn webm_with_tags(doctype: &str) -> Vec<u8> {
    let segment = tags(&[
        simple_tag("PROMPT", "a cat"),
        simple_tag("WORKFLOW", r#"{"nodes":[]}"#),
    ]
    .concat());
    webm(doctype, &segment)
}

/// 構造的終端で後続の `Tags` へ進むファイル（unknown-size Cluster）。
fn webm_with_unknown_size_cluster() -> Vec<u8> {
    let mut cluster_payload = element(&ID_TIMECODE, &[0]);
    cluster_payload.extend_from_slice(&element(&ID_SIMPLE_BLOCK, &[0x81, 1, 2, 3]));
    let cluster = unknown_size_element(&ID_CLUSTER, &cluster_payload);
    let mut segment = cluster;
    segment.extend_from_slice(&tags(&simple_tag("PROMPT", "after cluster")));
    let mut file = ebml_header("webm");
    file.extend_from_slice(&element(&ID_SEGMENT, &segment));
    file
}

/// 主経路が壊れ、`Tags` のバイト走査で回収するファイル。
fn webm_requiring_fallback() -> Vec<u8> {
    let mut payload = element(&ID_TIMECODE, &[0]);
    payload.extend_from_slice(&ID_CLUSTER);
    payload.extend_from_slice(&vint(usize::MAX / 2));
    payload.extend_from_slice(&tags(&simple_tag("PROMPT", "recovered prompt")));
    let cluster = unknown_size_element(&ID_CLUSTER, &payload);
    let mut file = ebml_header("webm");
    file.extend_from_slice(&element(&ID_SEGMENT, &cluster));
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
fn cli_prints_webm_records_without_an_incomplete_line() {
    let fixture = TempFixture::new("webm", &webm_with_tags("webm"));
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== WebM File: <fixture> ===\n--- prompt ---\na cat\n--- workflow ---\n{\"nodes\":[]}\n"
    );
    assert!(!stdout.contains("(Scan incomplete"));
}

#[test]
fn cli_prints_the_incomplete_line_for_a_fallback_scan() {
    let fixture = TempFixture::new("webm", &webm_requiring_fallback());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== WebM File: <fixture> ===\n--- prompt ---\nrecovered prompt\n(Scan incomplete: structure-unresolved)\n"
    );
}

#[test]
fn cli_uses_the_reported_format_for_the_heading() {
    let fixture = TempFixture::new("webm", &webm_with_tags("webm"));
    let (stdout, _) = run_cli(&fixture.path);
    assert!(stdout.starts_with("=== WebM File: "), "{stdout}");

    let fixture = TempFixture::new("mkv", &webm_with_tags("matroska"));
    let (stdout, _) = run_cli(&fixture.path);
    assert!(stdout.starts_with("=== MKV File: "), "{stdout}");
}

#[test]
fn cli_reports_no_metadata_for_a_matroska_file_without_tags() {
    let file = webm("webm", &element(&ID_SIMPLE_BLOCK, &[1, 2, 3]));
    let fixture = TempFixture::new("webm", &file);
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== WebM File: <fixture> ===\n(No metadata detected)\n"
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
fn scan_file_reports_webm_and_mkv_formats_with_completion() {
    let webm_fixture = TempFixture::new("webm", &webm_with_tags("webm"));
    let mut sink = CollectSink::default();
    let outcome = scan_file(&webm_fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Webm));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(outcome.incomplete_reason, None);
    assert_eq!(outcome.record_count, 2);
    assert_eq!(sink.records[0].0, Source::MatroskaTag);
    assert_eq!(sink.records[0].3.as_deref(), Some("PROMPT"));

    let mkv_fixture = TempFixture::new("mkv", &webm_with_tags("matroska"));
    let mut sink = CollectSink::default();
    let outcome = scan_file(&mkv_fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Mkv));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(outcome.record_count, 2);
}

#[test]
fn scan_file_treats_structural_termination_as_complete() {
    let fixture = TempFixture::new("webm", &webm_with_unknown_size_cluster());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(outcome.incomplete_reason, None);
    assert_eq!(sink.records.len(), 1);
    assert_eq!(sink.records[0].1, "prompt");
    assert_eq!(sink.records[0].4, None);
}

#[test]
fn scan_file_reports_incomplete_for_a_fallback_scan() {
    let fixture = TempFixture::new("webm", &webm_requiring_fallback());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.completion, ScanCompletion::Incomplete);
    assert_eq!(
        outcome.incomplete_reason,
        Some(ScanIncompleteReason::StructureUnresolved)
    );
    assert_eq!(outcome.record_count, 1);
    assert!(sink.records[0]
        .4
        .as_deref()
        .is_some_and(|detail| detail.contains("av-fallback-unproven")));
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
