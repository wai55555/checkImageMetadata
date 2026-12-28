//! 実サンプル由来のゴールデンファイル（ComfyUI core `SaveVideo` / `SaveAudioAdvanced`）の
//! 回帰テスト。
//!
//! フィクスチャは空入力の最小ワークフロー（`EmptyImage` / `EmptyAudio` 等だけで構成され、
//! 自由記述のプロンプトを含まないことを確認済み）から生成された実ファイルをそのまま
//! 固定したもの。本文の文字列そのものは検証せず、形式・Source・レコード構成・キー・
//! JSON グラフ構造・付随レコードだけを固定する。生成条件とハッシュは
//! `tests/fixtures/real_samples_20261229/README.md` を参照。

use fast_meta::av_keys::{role_of, role_of_ignore_ascii_case, AvKeyRole};
use fast_meta::{
    scan_file, Format, RecordSink, RecordView, ScanCompletion, ScanIncompleteReason, ScanOptions,
    Source,
};
use std::path::PathBuf;

const LAVF: &str = "Lavf63.1.102";
const VIDEO_NODES: [&str; 3] = ["CreateVideo", "EmptyImage", "SaveVideo"];
const AUDIO_NODES: [&str; 2] = ["EmptyAudio", "SaveAudioAdvanced"];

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
    /// レコード順どおりのキーワード列（重複もそのまま残す）。
    fn keywords_in_order(&self) -> Vec<&str> {
        self.records
            .iter()
            .map(|record| record.keyword.as_deref().unwrap_or(""))
            .collect()
    }

    fn assert_record(
        &self,
        index: usize,
        label: &str,
        keyword: &str,
        detail: Option<&str>,
    ) -> &str {
        let record = self
            .records
            .get(index)
            .unwrap_or_else(|| panic!("missing record at index {index}"));
        assert_eq!(record.label, label, "label at index {index}");
        assert_eq!(
            record.keyword.as_deref(),
            Some(keyword),
            "keyword at index {index}"
        );
        assert_eq!(record.detail.as_deref(), detail, "detail at index {index}");
        &record.body
    }

    fn assert_single_source(&self, source: Source) {
        assert!(
            self.records.iter().all(|record| record.source == source),
            "all records come from {source:?}"
        );
    }

}

fn assert_prompt_graph(body: &str, expected_classes: &[&str]) -> usize {
    let value: serde_json::Value = serde_json::from_str(body).expect("prompt is valid JSON");
    let nodes = value.as_object().expect("prompt is an object");
    let mut classes: Vec<&str> = Vec::new();
    for node in nodes.values() {
        let node = node.as_object().expect("prompt node is an object");
        classes.push(
            node.get("class_type")
                .and_then(|value| value.as_str())
                .expect("prompt node has class_type"),
        );
        let inputs = node
            .get("inputs")
            .and_then(|value| value.as_object())
            .expect("prompt node has inputs object");
        assert!(!inputs.is_empty(), "prompt node has inputs");
    }
    classes.sort_unstable();
    let mut expected = expected_classes.to_vec();
    expected.sort_unstable();
    assert_eq!(classes, expected);
    nodes.len()
}

fn assert_workflow_graph(body: &str, expected_classes: &[&str], expected_links: usize) {
    let value: serde_json::Value = serde_json::from_str(body).expect("workflow is valid JSON");
    let workflow = value.as_object().expect("workflow is an object");
    for field in ["last_link_id", "last_node_id", "links", "nodes", "version"] {
        assert!(workflow.contains_key(field), "workflow has {field}");
    }
    let nodes = workflow
        .get("nodes")
        .and_then(|value| value.as_array())
        .expect("workflow has nodes array");
    let mut types: Vec<&str> = Vec::new();
    for node in nodes {
        let node = node.as_object().expect("workflow node is an object");
        types.push(
            node.get("type")
                .and_then(|value| value.as_str())
                .expect("workflow node has type"),
        );
    }
    types.sort_unstable();
    let mut expected = expected_classes.to_vec();
    expected.sort_unstable();
    assert_eq!(types, expected);
    let links = workflow
        .get("links")
        .and_then(|value| value.as_array())
        .expect("workflow has links array");
    assert_eq!(links.len(), expected_links);
}

// ---- SaveVideo（ISOBMFF: mp4 / mov） ----

#[test]
fn golden_savevideo_mp4_real_sample_keeps_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveVideo_mp4_00001_.mp4");
    assert_eq!(scan.format, Some(Format::Mp4));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.incomplete_reason, None);
    assert_eq!(scan.records.len(), 3);
    scan.assert_single_source(Source::Mp4Meta);
    assert_eq!(scan.keywords_in_order(), ["workflow", "prompt", "encoder"]);
    let workflow = scan.assert_record(0, "workflow", "workflow", None);
    let prompt = scan.assert_record(1, "prompt", "prompt", None);
    let encoder = scan.assert_record(2, "Encoder", "encoder", None);
    assert_workflow_graph(workflow, &VIDEO_NODES, 0);
    assert_prompt_graph(prompt, &VIDEO_NODES);
    assert_eq!(encoder, LAVF);
    assert_generation_keywords("prompt", "workflow");
    assert_eq!(role_of("encoder"), AvKeyRole::Ancillary);
}

#[test]
fn golden_savevideo_mov_real_sample_keeps_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveVideo_mov_00001_.mov");
    assert_eq!(scan.format, Some(Format::Mov));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.incomplete_reason, None);
    assert_eq!(scan.records.len(), 3);
    scan.assert_single_source(Source::Mp4Meta);
    assert_eq!(scan.keywords_in_order(), ["workflow", "prompt", "encoder"]);
    let workflow = scan.assert_record(0, "workflow", "workflow", None);
    let prompt = scan.assert_record(1, "prompt", "prompt", None);
    let encoder = scan.assert_record(2, "Encoder", "encoder", None);
    assert_workflow_graph(workflow, &VIDEO_NODES, 0);
    assert_prompt_graph(prompt, &VIDEO_NODES);
    assert_eq!(encoder, LAVF);
}

#[test]
fn realsample_savevideo_mp4_without_extra_pnginfo_has_prompt_only() {
    let scan = scan_fixture("realsample_SaveVideo_mp4_00001_.mp4");
    assert_eq!(scan.format, Some(Format::Mp4));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.incomplete_reason, None);
    assert_eq!(scan.records.len(), 2);
    scan.assert_single_source(Source::Mp4Meta);
    assert_eq!(scan.keywords_in_order(), ["prompt", "encoder"]);
    let prompt = scan.assert_record(0, "prompt", "prompt", None);
    let encoder = scan.assert_record(1, "Encoder", "encoder", None);
    assert_prompt_graph(prompt, &VIDEO_NODES);
    assert_eq!(encoder, LAVF);
}

// ---- SaveVideo（Matroska: mkv / webm） ----

fn assert_matroska_video_sample(name: &str, format: Format) {
    let scan = scan_fixture(name);
    assert_eq!(scan.format, Some(format));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.incomplete_reason, None);
    assert_eq!(scan.records.len(), 6);
    scan.assert_single_source(Source::MatroskaTag);
    assert_eq!(
        scan.keywords_in_order(),
        [
            "WORKFLOW",
            "PROMPT",
            "ENCODER",
            "DURATION",
            "MuxingApp",
            "WritingApp"
        ]
    );
    let workflow = scan.assert_record(0, "workflow", "WORKFLOW", None);
    let prompt = scan.assert_record(1, "prompt", "PROMPT", None);
    let encoder = scan.assert_record(2, "Encoder", "ENCODER", None);
    let duration = scan.assert_record(3, "DURATION", "DURATION", None);
    let muxing = scan.assert_record(
        4,
        "Muxing App",
        "MuxingApp",
        Some("origin=segment-info"),
    );
    let writing = scan.assert_record(
        5,
        "Writing App",
        "WritingApp",
        Some("origin=segment-info"),
    );
    assert_workflow_graph(workflow, &VIDEO_NODES, 0);
    assert_prompt_graph(prompt, &VIDEO_NODES);
    assert_eq!(encoder, LAVF);
    assert_eq!(duration, "00:00:01.000000000");
    assert_eq!(muxing, LAVF);
    assert_eq!(writing, LAVF);
    assert_generation_keywords("PROMPT", "WORKFLOW");
}

#[test]
fn golden_savevideo_mkv_real_sample_keeps_prompt_and_workflow() {
    assert_matroska_video_sample("golden_SaveVideo_mkv_00001_.mkv", Format::Mkv);
}

#[test]
fn golden_savevideo_webm_real_sample_keeps_prompt_and_workflow() {
    assert_matroska_video_sample("golden_SaveVideo_webm_00001_.webm", Format::Webm);
}

// ---- SaveAudioAdvanced（mp3 / flac / opus） ----

#[test]
fn golden_saveaudioadvanced_mp3_real_sample_keeps_txxx_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveAudioAdvanced_mp3_00001.mp3");
    assert_eq!(scan.format, Some(Format::Mp3));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.incomplete_reason, None);
    assert_eq!(scan.records.len(), 3);
    scan.assert_single_source(Source::Id3);
    assert_eq!(scan.keywords_in_order(), ["prompt", "workflow", "TSSE"]);
    let prompt = scan.assert_record(0, "prompt", "prompt", None);
    let workflow = scan.assert_record(1, "workflow", "workflow", None);
    let encoder = scan.assert_record(2, "Encoder", "TSSE", None);
    assert_prompt_graph(prompt, &AUDIO_NODES);
    assert_workflow_graph(workflow, &AUDIO_NODES, 0);
    assert_eq!(encoder, LAVF);
    assert_generation_keywords("prompt", "workflow");
}

#[test]
fn golden_saveaudioadvanced_flac_real_sample_keeps_prompt_and_workflow() {
    let scan = scan_fixture("golden_SaveAudioAdvanced_flac_00001.flac");
    assert_eq!(scan.format, Some(Format::Flac));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.incomplete_reason, None);
    assert_eq!(scan.records.len(), 4);
    scan.assert_single_source(Source::FlacComment);
    assert_eq!(
        scan.keywords_in_order(),
        ["vendor", "prompt", "workflow", "encoder"]
    );
    let vendor = scan.assert_record(0, "vendor", "vendor", None);
    let prompt = scan.assert_record(1, "prompt", "prompt", None);
    let workflow = scan.assert_record(2, "workflow", "workflow", None);
    let encoder = scan.assert_record(3, "Encoder", "encoder", None);
    assert_eq!(vendor, LAVF);
    assert_prompt_graph(prompt, &AUDIO_NODES);
    assert_workflow_graph(workflow, &AUDIO_NODES, 0);
    assert_eq!(encoder, LAVF);
    assert_generation_keywords("prompt", "workflow");
}

#[test]
fn golden_saveaudioadvanced_opus_real_sample_keeps_stream_level_prompt_and_workflow() {
    // 実ファイルの OpusTags（stream 側コメント）には prompt と workflow が入っている。
    let scan = scan_fixture("golden_SaveAudioAdvanced_opus_00001.opus");
    assert_eq!(scan.format, Some(Format::Opus));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.incomplete_reason, None);
    assert_eq!(scan.records.len(), 4);
    scan.assert_single_source(Source::OggComment);
    assert_eq!(
        scan.keywords_in_order(),
        ["vendor", "prompt", "workflow", "encoder"]
    );
    let vendor = scan.assert_record(0, "vendor", "vendor", Some("stream=0"));
    let prompt = scan.assert_record(1, "prompt", "prompt", Some("stream=0"));
    let workflow = scan.assert_record(2, "workflow", "workflow", Some("stream=0"));
    let encoder = scan.assert_record(3, "Encoder", "encoder", Some("stream=0"));
    assert_eq!(vendor, LAVF);
    assert_prompt_graph(prompt, &AUDIO_NODES);
    assert_workflow_graph(workflow, &AUDIO_NODES, 0);
    assert_eq!(encoder, LAVF);
    assert_generation_keywords("prompt", "workflow");
}

#[test]
fn realsample_saveaudioadvanced_opus_without_extra_pnginfo_has_prompt_only() {
    let scan = scan_fixture("realsample_SaveAudioAdvanced_opus_00001.opus");
    assert_eq!(scan.format, Some(Format::Opus));
    assert_eq!(scan.completion, ScanCompletion::Complete);
    assert_eq!(scan.incomplete_reason, None);
    assert_eq!(scan.records.len(), 3);
    scan.assert_single_source(Source::OggComment);
    assert_eq!(scan.keywords_in_order(), ["vendor", "prompt", "encoder"]);
    let vendor = scan.assert_record(0, "vendor", "vendor", Some("stream=0"));
    let prompt = scan.assert_record(1, "prompt", "prompt", Some("stream=0"));
    let encoder = scan.assert_record(2, "Encoder", "encoder", Some("stream=0"));
    assert_eq!(vendor, LAVF);
    assert_prompt_graph(prompt, &AUDIO_NODES);
    assert_eq!(encoder, LAVF);
}

fn assert_generation_keywords(prompt: &str, workflow: &str) {
    assert_eq!(
        role_of_ignore_ascii_case(prompt),
        AvKeyRole::Generation
    );
    assert_eq!(role_of_ignore_ascii_case(workflow), AvKeyRole::Workflow);
}
