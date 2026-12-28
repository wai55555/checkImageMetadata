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
const VIDEO_NODES: [(&str, &str); 3] = [
    ("1", "EmptyImage"),
    ("2", "CreateVideo"),
    ("3", "SaveVideo"),
];
const AUDIO_NODES: [(&str, &str); 2] = [("1", "EmptyAudio"), ("3", "SaveAudioAdvanced")];

/// フィクスチャの来歴（サイズと CRC32）。SHA-256 は README の手動照合用。
const FIXTURE_FILES: [(&str, usize, u32); 9] = [
    ("golden_SaveAudioAdvanced_flac_00001.flac", 8944, 0x4afbf787),
    ("golden_SaveAudioAdvanced_mp3_00001.mp3", 3082, 0x665ee2db),
    ("golden_SaveAudioAdvanced_opus_00001.opus", 898, 0x711d5262),
    ("golden_SaveVideo_mkv_00001_.mkv", 2166, 0x186396ba),
    ("golden_SaveVideo_mov_00001_.mov", 2615, 0xf29ef5b4),
    ("golden_SaveVideo_mp4_00001_.mp4", 2526, 0x16e15cc0),
    ("golden_SaveVideo_webm_00001_.webm", 1410, 0x880fe748),
    ("realsample_SaveAudioAdvanced_opus_00001.opus", 544, 0xe8b445f1),
    ("realsample_SaveVideo_mp4_00001_.mp4", 2082, 0x59058885),
];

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

fn expected_map(expected: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
    expected
        .iter()
        .map(|(id, class)| ((*id).to_owned(), (*class).to_owned()))
        .collect()
}

fn assert_prompt_graph(body: &str, expected: &[(&str, &str)]) {
    let value: serde_json::Value = serde_json::from_str(body).expect("prompt is valid JSON");
    let nodes = value.as_object().expect("prompt is an object");
    let mut actual: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for (id, node) in nodes {
        let node = node.as_object().expect("prompt node is an object");
        let class = node
            .get("class_type")
            .and_then(|value| value.as_str())
            .expect("prompt node has class_type");
        let inputs = node
            .get("inputs")
            .and_then(|value| value.as_object())
            .expect("prompt node has inputs object");
        assert!(!inputs.is_empty(), "prompt node has inputs");
        actual.insert(id.clone(), class.to_owned());
    }
    assert_eq!(actual, expected_map(expected));
}

fn assert_workflow_graph(body: &str, expected: &[(&str, &str)], expected_links: usize) {
    let value: serde_json::Value = serde_json::from_str(body).expect("workflow is valid JSON");
    let workflow = value.as_object().expect("workflow is an object");
    for field in ["last_link_id", "last_node_id", "links", "nodes", "version"] {
        assert!(workflow.contains_key(field), "workflow has {field}");
    }
    assert_eq!(
        workflow.get("last_node_id").and_then(|value| value.as_u64()),
        Some(3)
    );
    assert_eq!(
        workflow.get("last_link_id").and_then(|value| value.as_u64()),
        Some(2)
    );
    assert_eq!(
        workflow.get("version").and_then(|value| value.as_f64()),
        Some(0.4)
    );
    let nodes = workflow
        .get("nodes")
        .and_then(|value| value.as_array())
        .expect("workflow has nodes array");
    let mut actual: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for node in nodes {
        let node = node.as_object().expect("workflow node is an object");
        let id = node
            .get("id")
            .and_then(|value| value.as_u64())
            .expect("workflow node has id");
        let node_type = node
            .get("type")
            .and_then(|value| value.as_str())
            .expect("workflow node has type");
        assert!(
            actual.insert(id.to_string(), node_type.to_owned()).is_none(),
            "duplicate workflow node id {id}"
        );
    }
    assert_eq!(nodes.len(), expected.len(), "workflow node count");
    assert_eq!(actual, expected_map(expected));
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

#[test]
fn fixture_files_match_recorded_size_and_crc32() {
    for (name, expected_len, expected_crc) in FIXTURE_FILES {
        let bytes = std::fs::read(fixture_path(name)).expect("read fixture");
        assert_eq!(bytes.len(), expected_len, "size of {name}");
        assert_eq!(crc32fast::hash(&bytes), expected_crc, "crc32 of {name}");
    }
}

#[test]
fn fixture_directory_and_readme_match_the_recorded_table() {
    let directory = fixture_path("");
    let mut names: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&directory).expect("read fixture directory") {
        let entry = entry.expect("fixture directory entry");
        assert!(
            entry.path().is_file(),
            "unexpected non-file entry: {:?}",
            entry.path()
        );
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    let mut expected_names: Vec<String> = FIXTURE_FILES
        .iter()
        .map(|(name, _, _)| (*name).to_owned())
        .collect();
    expected_names.push("README.md".to_owned());
    expected_names.sort();
    assert_eq!(names, expected_names);

    let readme = std::fs::read_to_string(directory.join("README.md")).expect("read fixture README");
    let header_lines: Vec<&str> = readme
        .lines()
        .filter(|line| line.starts_with("| ファイル"))
        .collect();
    assert_eq!(header_lines.len(), 1, "README table header count");
    assert_eq!(
        header_lines[0].split(" | ").count(),
        5,
        "README header must have 5 columns"
    );
    let separators: Vec<&str> = readme
        .lines()
        .filter(|line| line.starts_with("|---"))
        .collect();
    assert_eq!(separators, ["|---|---|---|---|---|"], "README separator row");
    let mut readme_names: Vec<String> = Vec::new();
    for line in readme.lines() {
        if line.trim_start().starts_with('|') && line != line.trim_start() {
            panic!("indented README table row: {line}");
        }
        if line.starts_with("| ファイル") || line.starts_with("|---") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("| `") {
            let Some((name, tail)) = rest.split_once('`') else {
                panic!("malformed README table row: {line}");
            };
            assert!(
                tail.starts_with(" | "),
                "README table row must use canonical column layout: {line}"
            );
            assert_eq!(
                line.split(" | ").count(),
                5,
                "README table row must have 5 columns: {line}"
            );
            assert!(line.ends_with(" |"), "README table row must end with |: {line}");
            readme_names.push(name.to_owned());
        } else if line.starts_with('|') {
            panic!("non-canonical README table row: {line}");
        }
    }
    readme_names.sort();
    let mut expected_table_names: Vec<String> = FIXTURE_FILES
        .iter()
        .map(|(name, _, _)| (*name).to_owned())
        .collect();
    expected_table_names.sort();
    assert_eq!(
        readme_names, expected_table_names,
        "README table rows must match the fixture list exactly"
    );
    for (name, expected_len, expected_crc) in FIXTURE_FILES {
        let prefix = format!("| `{name}`");
        let rows: Vec<&str> = readme
            .lines()
            .filter(|line| line.starts_with(&prefix))
            .collect();
        assert_eq!(rows.len(), 1, "README row count for {name}");
        let columns: Vec<&str> = rows[0].split(" | ").collect();
        let expected_len_text = expected_len.to_string();
        let expected_crc_text = format!("0x{expected_crc:08x}");
        assert_eq!(columns.get(2).map(|value| value.trim()), Some(expected_len_text.as_str()), "README size for {name}");
        assert_eq!(columns.get(3).map(|value| value.trim()), Some(expected_crc_text.as_str()), "README crc32 for {name}");
    }
}
