//! Phase 6（GIF コメント拡張／XMP アプリケーション拡張）の CLI・データモデルのケース。
//!
//! 合成フィクスチャだけを使う（MooshieUI 形式の実サンプルは未提供のため、実物での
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
            "fast-meta-phase6-av-{}-{id}",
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

const XMP_TRAILER_LEN: usize = 258;

fn sub_blocks(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in data.chunks(255) {
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
    out.push(0);
    out
}

fn header(signature: &[u8; 6]) -> Vec<u8> {
    let mut out = signature.to_vec();
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&[0x80, 0, 0]);
    out.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
    out
}

fn comment(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x21, 0xFE];
    out.extend_from_slice(&sub_blocks(data));
    out
}

fn trailer() -> Vec<u8> {
    let mut out = vec![0x01u8];
    for value in (1u8..=255).rev() {
        out.push(value);
    }
    out.extend_from_slice(&[0, 0]);
    assert_eq!(out.len(), XMP_TRAILER_LEN);
    out
}

fn xmp_block(packet: &[u8]) -> Vec<u8> {
    let mut out = vec![0x21, 0xFF, 11];
    out.extend_from_slice(b"XMP DataXMP");
    out.extend_from_slice(packet);
    out.extend_from_slice(&trailer());
    out
}

fn xmp_packet(description: &str) -> Vec<u8> {
    format!(
        "<?xpacket begin=\"\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\
<x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'>\
<rdf:Description xmlns:d='http://purl.org/dc/elements/1.1/'><d:description>{description}</d:description></rdf:Description>\
</rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>"
    )
    .into_bytes()
}

fn image() -> Vec<u8> {
    let mut out = vec![0x2C];
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.push(0);
    out.push(2);
    out.extend_from_slice(&sub_blocks(&[0x44, 0x01]));
    out
}

fn gif(signature: &[u8; 6], blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut out = header(signature);
    for block in blocks {
        out.extend_from_slice(block);
    }
    out.push(0x3B);
    out
}

/// MooshieUI 形式（コメント拡張に SwarmUI 形式の JSON）。
fn mooshie_gif() -> Vec<u8> {
    gif(
        b"GIF89a",
        &[
            comment(
                br#"{"sui_extra_data":"{}","sui_image_params":{"prompt":"a cat","negativeprompt":"low quality","steps":20}}"#,
            ),
            image(),
        ],
    )
}

/// メタデータを持たない通常の GIF。
fn plain_gif() -> Vec<u8> {
    gif(b"GIF89a", &[image(), image()])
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
fn cli_prints_the_gif_comment_payload() {
    let fixture = TempFixture::new("gif", &mooshie_gif());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert!(stdout.starts_with("=== GIF File: <fixture> ===\n--- Comment ---\n"), "{stdout}");
    assert!(
        stdout.contains(r#""sui_image_params":{"prompt":"a cat""#),
        "{stdout}"
    );
    assert!(!stdout.contains("(Scan incomplete"));
}

#[test]
fn cli_prints_gif_xmp_records() {
    let fixture = TempFixture::new(
        "gif",
        &gif(b"GIF89a", &[xmp_block(&xmp_packet("gif xmp")), image()]),
    );
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== GIF File: <fixture> ===\n--- XMP Description ---\ngif xmp\n"
    );
}

#[test]
fn cli_reports_no_metadata_for_a_plain_gif() {
    let fixture = TempFixture::new("gif", &plain_gif());
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert_eq!(
        stdout,
        "=== GIF File: <fixture> ===\n(No metadata detected)\n"
    );
    assert!(!stdout.contains("(No EXIF marker found)"));
}

#[test]
fn cli_reports_an_incomplete_gif_scan() {
    let mut file = header(b"GIF89a");
    file.extend_from_slice(&[0x00, 0x00, 0x00]);
    file.extend_from_slice(&comment(b"recovered comment"));
    file.push(0x3B);
    let fixture = TempFixture::new("gif", &file);
    let (stdout, _) = run_cli(&fixture.path);
    let stdout = stdout.replace(fixture.path.to_str().unwrap(), "<fixture>");
    assert!(
        stdout.ends_with("(Scan incomplete: structure-unresolved)\n"),
        "{stdout}"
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
fn scan_file_reports_gif_with_completion() {
    let fixture = TempFixture::new("gif", &mooshie_gif());
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Gif));
    assert_eq!(outcome.completion, ScanCompletion::Complete);
    assert_eq!(outcome.incomplete_reason, None);
    assert_eq!(outcome.record_count, 1);
    assert_eq!(sink.records[0].0, Source::GifComment);
    assert!(sink.records[0].2.starts_with(r#"{"sui_extra_data""#));
}

#[test]
fn scan_file_reads_both_comment_and_xmp() {
    let fixture = TempFixture::new(
        "gif",
        &gif(
            b"GIF89a",
            &[
                comment(b"a comment"),
                xmp_block(&xmp_packet("gif xmp")),
                image(),
            ],
        ),
    );
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.record_count, 2);
    assert_eq!(sink.records[0].0, Source::GifComment);
    assert_eq!(sink.records[1].0, Source::GifXmp);
    assert_eq!(sink.records[1].2, "gif xmp");
}

#[test]
fn scan_file_accepts_gif87a() {
    let fixture = TempFixture::new("gif", &gif(b"GIF87a", &[comment(b"a gif87a comment")]));
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.format, Some(Format::Gif));
    assert_eq!(outcome.record_count, 1);
}

#[test]
fn scan_file_reports_incomplete_for_a_resynchronised_gif() {
    let mut file = header(b"GIF89a");
    file.extend_from_slice(&[0x00, 0x00]);
    file.extend_from_slice(&comment(b"recovered"));
    file.push(0x3B);
    let fixture = TempFixture::new("gif", &file);
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert_eq!(outcome.completion, ScanCompletion::Incomplete);
    assert_eq!(
        outcome.incomplete_reason,
        Some(ScanIncompleteReason::StructureUnresolved)
    );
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

#[test]
fn an_ordinary_gif_does_not_gain_keys_that_are_not_stored() {
    let fixture = TempFixture::new("gif", &plain_gif());
    let mut sink = CollectSink::default();
    scan_file(&fixture.path, &ScanOptions::default(), &mut sink).unwrap();
    assert!(sink.records.is_empty());
}
