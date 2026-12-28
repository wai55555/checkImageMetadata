//! 実サンプル由来のゴールデンファイル（ComfyUI core `SaveVideo` / `SaveAudioAdvanced`）の
//! 回帰テスト。
//!
//! フィクスチャは空入力の最小ワークフロー（`EmptyImage` / `EmptyAudio` 等だけで構成され、
//! 自由記述のプロンプトを含まないことを確認済み）から生成された実ファイルをそのまま
//! 固定したもの。本文の文字列そのものは検証せず、形式・Source・キー構成・JSON 構造だけを
//! 固定する。

use fast_meta::av_keys::{role_of, role_of_ignore_ascii_case, AvKeyRole};
use fast_meta::{
    scan_file, Format, RecordSink, RecordView, ScanCompletion, ScanIncompleteReason, ScanOptions,
    Source,
};
use std::collections::BTreeSet;
use std::path::PathBuf;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/real_samples_20261229")
        .join(name)
}

struct Collected {
    source: Source,
    label: String,
    keyword: Option<String>,
    detail: Option<String>,
    body: String,
}

#[derive(Default)]
struct CollectSink {
    records: Vec<Collected>,
}

impl RecordSink for CollectSink {
    fn on_record(&mut self, record: &RecordView<'_>) {
        self.records.push(Collected {
            source: record.source,
            label: record.label.to_string(),
            keyword: record.keyword.as_ref().map(ToString::to_string),
            detail: record.detail.as_ref().map(ToString::to_string),
            body: record.body.to_string(),
        });
    }
}

struct Scanned {
    format: Option<Format>,
    completion: ScanCompletion,
    incomplete_reason: Option<ScanIncompleteReason>,
    records: Vec<Collected>,
}

fn scan_fixture(name: &str) -> Scanned {
    let mut sink = CollectSink::default();
    let outcome = scan_file(&fixture_path(name), &ScanOptions::default(), &mut sink)
        .expect("scan real sample fixture");
    Scanned {
        format: outcome.format,
        completion: outcome.completion,
        incomplete_reason: outcome.incomplete_reason,
        records: sink.records,
    }
}

impl Scanned {
    fn keywords(&self) -> Vec<&str> {
        let set: BTreeSet<&str> = self
            .records
            .iter()
            .filter_map(|record| record.keyword.as_deref())
            .collect();
        set.into_iter().collect()
    }

    fn record(&self, keyword: &str) -> &Collected {
        self.records
            .iter()
            .find(|record| record.keyword.as_deref() == Some(keyword))
            .unwrap_or_else(|| panic!("missing record for {keyword}"))
    }
}

fn assert_prompt_graph(body: &str) {
    let value: serde_json::Value = serde_json::from_str(body).expect("prompt is valid JSON");
    let nodes = value.as_object().expect("prompt is an object");
    assert!(!nodes.is_empty(), "prompt has nodes");
    for node in nodes.values() {
        let node = node.as_object().expect("prompt node is an object");
        assert!(
            node.get("class_type").and_then(|value| value.as_str()).is_some(),
            "prompt node has class_type"
        );
        assert!(
            node.get("inputs").map(|value| value.is_object()).unwrap_or(false),
            "prompt node has inputs"
        );
    }
}

fn assert_workflow_graph(body: &str) {
    let value: serde_json::Value = serde_json::from_str(body).expect("workflow is valid JSON");
    let workflow = value.as_object().expect("workflow is an object");
    assert!(
        workflow.get("nodes").map(|value| value.is_array()).unwrap_or(false),
        "workflow has nodes"
    );
    assert!(
        workflow.get("links").map(|value| value.is_array()).unwrap_or(false),
        "workflow has links"
    );
}

fn assert_generation_keywords(scan: &Scanned, prompt: &str, workflow: &str) {
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.incomplete_reason, None);
    assert_eq!(scan.record(prompt).label, "prompt");
    assert_eq!(scan.record(workflow).label, "workflow");
    assert_eq!(
        role_of_ignore_ascii_case(prompt),
        AvKeyRole::Generation
    );
    assert_eq!(role_of_ignore_ascii_case(workflow), AvKeyRole::Workflow);
    assert_prompt_graph(&scan.record(prompt).body);
    assert_workflow_graph(&scan.record(workflow).body);
}

// ---- SaveVideo（ISOBMFF: mp4 / mov） ----

#[test]
fn golden_savevideo_mp4_real_sample_keeps_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveVideo_mp4_00001_.mp4");
    assert_eq!(scan.format, Some(Format::Mp4));
    assert_eq!(scan.keywords(), ["encoder", "prompt", "workflow"]);
    assert!(scan.records.iter().all(|record| record.source == Source::Mp4Meta));
    assert_generation_keywords(&scan, "prompt", "workflow");
    assert_eq!(role_of("encoder"), AvKeyRole::Ancillary);
}

#[test]
fn golden_savevideo_mov_real_sample_keeps_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveVideo_mov_00001_.mov");
    assert_eq!(scan.format, Some(Format::Mov));
    assert_eq!(scan.keywords(), ["encoder", "prompt", "workflow"]);
    assert!(scan.records.iter().all(|record| record.source == Source::Mp4Meta));
    assert_generation_keywords(&scan, "prompt", "workflow");
}

#[test]
fn realsample_savevideo_mp4_without_extra_pnginfo_has_prompt_only() {
    let scan = scan_fixture("realsample_SaveVideo_mp4_00001_.mp4");
    assert_eq!(scan.format, Some(Format::Mp4));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.keywords(), ["encoder", "prompt"]);
    assert!(scan.records.iter().all(|record| record.source == Source::Mp4Meta));
    assert_prompt_graph(&scan.record("prompt").body);
}

// ---- SaveVideo（Matroska: mkv / webm） ----

#[test]
fn golden_savevideo_mkv_real_sample_keeps_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveVideo_mkv_00001_.mkv");
    assert_eq!(scan.format, Some(Format::Mkv));
    assert!(
        scan.records.iter().all(|record| record.source == Source::MatroskaTag),
        "all records come from Matroska Tags or Segment Info"
    );
    assert_eq!(
        scan.keywords(),
        [
            "DURATION",
            "ENCODER",
            "MuxingApp",
            "PROMPT",
            "WORKFLOW",
            "WritingApp"
        ]
    );
    assert_generation_keywords(&scan, "PROMPT", "WORKFLOW");
    assert_eq!(scan.record("MuxingApp").detail.as_deref(), Some("origin=segment-info"));
    assert_eq!(scan.record("WritingApp").detail.as_deref(), Some("origin=segment-info"));
}

#[test]
fn golden_savevideo_webm_real_sample_keeps_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveVideo_webm_00001_.webm");
    assert_eq!(scan.format, Some(Format::Webm));
    assert!(scan.records.iter().all(|record| record.source == Source::MatroskaTag));
    assert_eq!(
        scan.keywords(),
        [
            "DURATION",
            "ENCODER",
            "MuxingApp",
            "PROMPT",
            "WORKFLOW",
            "WritingApp"
        ]
    );
    assert_generation_keywords(&scan, "PROMPT", "WORKFLOW");
}

// ---- SaveAudioAdvanced（mp3 / flac / opus） ----

#[test]
fn golden_saveaudioadvanced_mp3_real_sample_keeps_txxx_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveAudioAdvanced_mp3_00001.mp3");
    assert_eq!(scan.format, Some(Format::Mp3));
    assert_eq!(scan.keywords(), ["TSSE", "prompt", "workflow"]);
    assert!(scan.records.iter().all(|record| record.source == Source::Id3));
    assert_generation_keywords(&scan, "prompt", "workflow");
    assert_eq!(scan.record("TSSE").label, "Encoder");
    assert_eq!(scan.record("TSSE").detail, None);
}

#[test]
fn golden_saveaudioadvanced_flac_real_sample_keeps_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveAudioAdvanced_flac_00001.flac");
    assert_eq!(scan.format, Some(Format::Flac));
    assert_eq!(scan.keywords(), ["encoder", "prompt", "vendor", "workflow"]);
    assert!(scan.records.iter().all(|record| record.source == Source::FlacComment));
    assert_generation_keywords(&scan, "prompt", "workflow");
    assert_eq!(scan.record("vendor").label, "vendor");
}

#[test]
fn golden_saveaudioadvanced_opus_real_sample_keeps_stream_level_prompt_and_workflow() {
    // 実ファイルの OpusTags（stream 側コメント）には prompt と workflow が入っている。
    let scan = scan_fixture("golden_SaveAudioAdvanced_opus_00001.opus");
    assert_eq!(scan.format, Some(Format::Opus));
    assert_eq!(scan.keywords(), ["encoder", "prompt", "vendor", "workflow"]);
    assert!(scan.records.iter().all(|record| record.source == Source::OggComment));
    assert!(
        scan.records
            .iter()
            .all(|record| record.detail.as_deref() == Some("stream=0"))
    );
    assert_generation_keywords(&scan, "prompt", "workflow");
}

#[test]
fn realsample_saveaudioadvanced_opus_without_extra_pnginfo_has_prompt_only() {
    let scan = scan_fixture("realsample_SaveAudioAdvanced_opus_00001.opus");
    assert_eq!(scan.format, Some(Format::Opus));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.keywords(), ["encoder", "prompt", "vendor"]);
    assert!(scan.records.iter().all(|record| record.source == Source::OggComment));
    assert_prompt_graph(&scan.record("prompt").body);
}
