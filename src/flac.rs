//! FLAC のメタデータブロック走査（仕様書 §6.4.3）。
//!
//! `fLaC` マジックの後ろに「ブロックヘッダ（最終ブロックフラグ1ビット＋type 7ビット、
//! 長さ3バイト BE）＋ペイロード」が並ぶ。type 4（VORBIS_COMMENT）の中身を
//! [`vorbis_comment`] へ渡し、type 6（PICTURE）は中身を読まず存在レコードを作る。
//! それ以外はサイズで読み飛ばす。
//!
//! 先頭に ID3v2 タグを前置した FLAC も受ける（§6.4.6）。タグサイズが壊れていて
//! `fLaC` の位置を構造で確認できない場合は、`fLaC` の出現を前方に探す復旧経路へ
//! 落ち、見つかった場合は unproven 印を付けて未完として返す。

use std::borrow::Cow;

use crate::extract::{Format, ScanIncompleteReason};
use crate::id3;
use crate::record::{self, DetailTokens, RecordView, Source};
use crate::vorbis_comment;

/// メタデータブロック1個の上限（Vorbis comment 全体）。§6.4.0。
const MAX_BLOCK_BYTES: usize = vorbis_comment::MAX_BLOCK_BYTES;
/// ファイルあたりのレコード総数上限。§6.4.0。
const MAX_TOTAL_RECORDS: usize = 16384;
/// ブロックヘッダ辿りの歩数上限。§6.4.0。
const MAX_BLOCK_STEPS: usize = 1_000_000;
/// 復旧経路で探す `fLaC` の候補上限。§6.4.0。
const MAX_RECOVERY_CANDIDATES: usize = 16;

const FLAC_MAGIC: &[u8; 4] = b"fLaC";
const BLOCK_STREAMINFO: u8 = 0;
const BLOCK_VORBIS_COMMENT: u8 = 4;
const BLOCK_PICTURE: u8 = 6;

/// FLAC の走査結果。
pub struct FlacScan {
    pub format: Format,
    pub records: Vec<RecordView<'static>>,
    /// 未完の理由（完了なら None）。§6.4.6。
    pub incomplete: Option<ScanIncompleteReason>,
}

/// マジックバイトから FLAC かどうかを判定する。
///
/// `fLaC` で始まる場合と、ID3v2 タグの直後（タグサイズ分進んだ位置）が `fLaC` の
/// 場合に [`Format::Flac`] を返す。タグサイズが壊れている場合は `fLaC` を前方に
/// 探し、妥当なブロック列が続くときだけ FLAC とみなす。
pub fn detect(bytes: &[u8]) -> Option<Format> {
    locate_start(bytes).map(|_| Format::Flac)
}

/// `fLaC` の直後（ブロック列の先頭）と、復旧経路を通ったかを返す。
fn locate_start(bytes: &[u8]) -> Option<(usize, bool)> {
    if bytes.get(..4) == Some(FLAC_MAGIC.as_slice()) {
        return Some((4, false));
    }
    if !id3::starts_with_tag(bytes) {
        return None;
    }
    if let Some(tag_len) = id3::tag_len(bytes) {
        // タグサイズが読めた場合、その直後が `fLaC` であるときだけ FLAC と判定する。
        if bytes.get(tag_len..tag_len.checked_add(4)?) == Some(FLAC_MAGIC.as_slice()) {
            return Some((tag_len + 4, false));
        }
        return None;
    }
    // タグサイズが壊れている。構造では `fLaC` の位置を確認できないため、
    // 前方の探索で妥当な `fLaC` を探す（復旧経路）。
    let mut search_from = 3usize;
    let limit = bytes.len().min(MAX_BLOCK_BYTES);
    let mut tried = 0usize;
    while tried < MAX_RECOVERY_CANDIDATES {
        let relative = memchr::memmem::find(&bytes[search_from..limit], FLAC_MAGIC)?;
        let found = search_from + relative;
        search_from = found + FLAC_MAGIC.len();
        tried += 1;
        if is_streaminfo_at(bytes, found + FLAC_MAGIC.len()) {
            return Some((found + FLAC_MAGIC.len(), true));
        }
    }
    None
}

/// `fLaC` の直後が STREAMINFO ブロック（type 0、長さ 34）か。
fn is_streaminfo_at(bytes: &[u8], offset: usize) -> bool {
    let Some(header) = bytes.get(offset..offset.saturating_add(4)) else {
        return false;
    };
    let kind = header[0] & 0x7F;
    let length = (usize::from(header[1]) << 16) | (usize::from(header[2]) << 8) | usize::from(header[3]);
    kind == BLOCK_STREAMINFO && length == 34
}

/// FLAC を走査する。FLAC でなければ None。
pub fn scan(bytes: &[u8]) -> Option<FlacScan> {
    let (mut cursor, recovered) = locate_start(bytes)?;
    let mut walker = Walker {
        records: Vec::new(),
        incomplete: None,
        recovered,
    };

    // 前置された ID3v2 タグは中身を落とさず別レコードとして残す。
    let mut record_limit_hit = false;
    if cursor != 4 {
        let tag_end = cursor - 4;
        let tag = id3::scan(&bytes[..tag_end]);
        if !walker.extend_records(tag.records) {
            record_limit_hit = true;
        }
        if let Some(reason) = tag.incomplete {
            walker.mark(reason);
        }
    }
    if recovered {
        walker.mark(ScanIncompleteReason::StructureUnresolved);
    }

    let mut steps = 0usize;
    while !record_limit_hit {
        if steps >= MAX_BLOCK_STEPS {
            walker.mark(ScanIncompleteReason::LimitReached);
            break;
        }
        steps += 1;
        let Some(header) = bytes.get(cursor..cursor.saturating_add(4)) else {
            // ブロックヘッダが読めない。対象ブロックが後ろにある可能性を否定できない。
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        let is_last = header[0] & 0x80 != 0;
        let kind = header[0] & 0x7F;
        let length =
            (usize::from(header[1]) << 16) | (usize::from(header[2]) << 8) | usize::from(header[3]);
        let payload_start = cursor + 4;
        let payload_end = payload_start.saturating_add(length);
        let Some(payload) = bytes.get(payload_start..payload_end) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };

        match kind {
            BLOCK_VORBIS_COMMENT => {
                if length > MAX_BLOCK_BYTES {
                    // ブロック上限。このブロックだけをスキップして続行する。
                    walker.mark(ScanIncompleteReason::LimitReached);
                } else {
                    let parsed = vorbis_comment::parse(
                        payload,
                        Source::FlacComment,
                        &[],
                        walker.recovered,
                    );
                    if !walker.extend_records(parsed.records) {
                        record_limit_hit = true;
                    }
                    if let Some(reason) = parsed.incomplete {
                        walker.mark(reason);
                    }
                }
            }
            BLOCK_PICTURE => record_limit_hit = !walker.push_picture(payload),
            // STREAMINFO 等の非メタデータブロックはサイズで読み飛ばす（未完にしない）。
            _ => {}
        }
        if record_limit_hit {
            // ファイルあたりのレコード総数上限。以後のブロックを打ち切る。
            break;
        }
        cursor = payload_end;
        if is_last {
            break;
        }
        if cursor >= bytes.len() {
            // 最終ブロックフラグが立たないまま末尾へ達した。
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        }
    }

    Some(FlacScan {
        format: Format::Flac,
        records: walker.records,
        incomplete: walker.incomplete,
    })
}

struct Walker {
    records: Vec<RecordView<'static>>,
    incomplete: Option<ScanIncompleteReason>,
    /// 復旧経路で `fLaC` を見つけたか（以後のレコードに印を付ける）。
    recovered: bool,
}

impl Walker {
    fn mark(&mut self, reason: ScanIncompleteReason) {
        // 構造の未解決を上限打ち切りより優先する。
        match self.incomplete {
            None => self.incomplete = Some(reason),
            Some(ScanIncompleteReason::StructureUnresolved) => {}
            Some(_) if reason == ScanIncompleteReason::StructureUnresolved => {
                self.incomplete = Some(reason);
            }
            Some(_) => {}
        }
    }

    /// レコードを1件追加する。上限に達していたら未完（上限打ち切り）を立てて false。
    fn push_record(&mut self, record: RecordView<'static>) -> bool {
        if self.records.len() >= MAX_TOTAL_RECORDS {
            self.mark(ScanIncompleteReason::LimitReached);
            return false;
        }
        self.records.push(record);
        true
    }

    /// まとめて追加する。上限で打ち切った場合は false。
    fn extend_records(&mut self, records: Vec<RecordView<'static>>) -> bool {
        for record in records {
            if !self.push_record(record) {
                return false;
            }
        }
        true
    }

    /// PICTURE ブロックの存在レコード。中身は読まず、存在とバイト長だけ残す。
    fn push_picture(&mut self, payload: &[u8]) -> bool {
        let mut tokens = DetailTokens::new();
        if self.recovered {
            tokens.push_token(record::AV_FALLBACK_UNPROVEN);
        }
        tokens.push_token("origin=picture");
        tokens.push_number("bytes", payload.len() as u64);
        self.push_record(RecordView {
            source: Source::FlacComment,
            label: Cow::Borrowed("Picture"),
            body: Cow::Owned(String::new()),
            keyword: Some(Cow::Borrowed("picture")),
            detail: tokens.finish(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{detect, scan, FlacScan, MAX_BLOCK_STEPS};
    use crate::extract::{Format, ScanIncompleteReason};
    use crate::record::{Source, AV_FALLBACK_UNPROVEN};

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

    fn streaminfo() -> Vec<u8> {
        block(0, &[0u8; 34], false)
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

    /// STREAMINFO＋VORBIS_COMMENT（最終ブロック）の最小構成。
    fn flac_with_comments(vendor: &str, entries: &[&str]) -> Vec<u8> {
        flac(&[
            streaminfo(),
            block(4, &comment_payload(vendor, entries), true),
        ])
    }

    fn bodies(scan: &FlacScan) -> Vec<&str> {
        scan.records.iter().map(|record| record.body.as_ref()).collect()
    }

    fn details(scan: &FlacScan) -> Vec<Option<&str>> {
        scan.records
            .iter()
            .map(|record| record.detail.as_deref())
            .collect()
    }

    /// ID3v2.3 タグ（10バイトヘッダ＋フレーム列）。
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

    fn id3_frame(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(payload);
        out
    }

    fn id3_text(id: &[u8; 4], value: &str) -> Vec<u8> {
        let mut payload = vec![3u8];
        payload.extend_from_slice(value.as_bytes());
        id3_frame(id, &payload)
    }

    fn id3_txxx(description: &str, value: &str) -> Vec<u8> {
        let mut payload = vec![3u8];
        payload.extend_from_slice(description.as_bytes());
        payload.push(0);
        payload.extend_from_slice(value.as_bytes());
        id3_frame(b"TXXX", &payload)
    }

    // ---- 形式判定 ----

    #[test]
    fn detect_reports_flac_for_the_magic_and_id3_prefixed_files() {
        assert_eq!(detect(b"fLaC"), Some(Format::Flac));
        assert_eq!(detect(&flac_with_comments("vendor", &[])), Some(Format::Flac));

        let tag = id3_tag(&id3_text(b"TIT2", "title"));
        let mut prefixed = tag.clone();
        prefixed.extend_from_slice(&flac_with_comments("vendor", &[]));
        assert_eq!(detect(&prefixed), Some(Format::Flac));

        // ID3 タグの直後が `fLaC` でないものは FLAC と判定しない。
        let mut not_flac = tag;
        not_flac.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        assert_eq!(detect(&not_flac), None);

        assert_eq!(detect(b"OggS"), None);
        assert_eq!(detect(b""), None);
    }

    // ---- ブロック走査 ----

    #[test]
    fn reads_the_vorbis_comment_block_with_the_vendor_record() {
        let file = flac_with_comments(
            "Lavf61.7.100",
            &["prompt=a cat", "workflow={\"nodes\":[]}"],
        );
        let scan = scan(&file).expect("flac");
        assert_eq!(scan.format, Format::Flac);
        assert_eq!(
            bodies(&scan),
            ["Lavf61.7.100", "a cat", "{\"nodes\":[]}"]
        );
        assert_eq!(scan.records[0].label, "vendor");
        assert_eq!(scan.records[1].label, "prompt");
        assert_eq!(scan.records[2].label, "workflow");
        assert!(scan
            .records
            .iter()
            .all(|record| record.source == Source::FlacComment));
        assert!(scan.records.iter().all(|record| record.detail.is_none()));
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn skips_non_metadata_blocks_and_stops_at_the_last_block_flag() {
        let file = flac(&[
            streaminfo(),
            block(1, &[0u8; 64], false),          // PADDING
            block(3, &[0u8; 18], false),          // SEEKTABLE
            block(2, b"APPLdata", false),         // APPLICATION
            block(4, &comment_payload("vendor", &["prompt=after skips"]), true),
            // 最終ブロックフラグの後ろは読まない。
            block(4, &comment_payload("ignored", &["prompt=not read"]), true),
        ]);
        let scan = scan(&file).expect("flac");
        assert_eq!(bodies(&scan), ["vendor", "after skips"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn picture_blocks_produce_presence_records_without_reading_the_content() {
        let picture = block(6, &[0u8; 40], false);
        let file = flac(&[
            streaminfo(),
            picture,
            block(4, &comment_payload("vendor", &["prompt=a cat"]), true),
        ]);
        let scan = scan(&file).expect("flac");
        assert_eq!(bodies(&scan), ["", "vendor", "a cat"]);
        assert_eq!(scan.records[0].label, "Picture");
        assert_eq!(scan.records[0].source, Source::FlacComment);
        assert_eq!(scan.records[0].detail.as_deref(), Some("origin=picture;bytes=40"));
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn missing_last_block_flag_is_reported_incomplete() {
        let file = flac(&[
            streaminfo(),
            block(4, &comment_payload("vendor", &["prompt=a cat"]), false),
        ]);
        let scan = scan(&file).expect("flac");
        assert_eq!(bodies(&scan), ["vendor", "a cat"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn truncated_block_is_reported_incomplete_but_keeps_earlier_records() {
        let mut file = flac(&[
            streaminfo(),
            block(4, &comment_payload("vendor", &["prompt=a cat"]), false),
        ]);
        // 後続ブロックのヘッダだけを置き、ペイロードを欠けさせる。
        file.extend_from_slice(&[6, 0x00, 0x10, 0x00]);
        let scan = scan(&file).expect("flac");
        assert_eq!(bodies(&scan), ["vendor", "a cat"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    // ---- ID3 前置 ----

    #[test]
    fn keeps_the_records_of_a_prefixed_id3_tag() {
        let tag = id3_tag(&[
            id3_text(b"TIT2", "prefixed title"),
            id3_txxx("prompt", "a prefixed prompt"),
        ]
        .concat());
        let mut file = tag;
        file.extend_from_slice(&flac_with_comments("vendor", &["prompt=from vorbis"]));

        let scan = scan(&file).expect("flac");
        assert_eq!(scan.format, Format::Flac);
        assert_eq!(
            bodies(&scan),
            ["prefixed title", "a prefixed prompt", "vendor", "from vorbis"]
        );
        assert_eq!(scan.records[0].source, Source::Id3);
        assert_eq!(scan.records[0].keyword.as_deref(), Some("TIT2"));
        assert_eq!(scan.records[1].label, "prompt");
        assert_eq!(scan.records[2].source, Source::FlacComment);
        assert_eq!(scan.incomplete, None);
        assert!(scan.records.iter().all(|record| record.detail.is_none()));
    }

    #[test]
    fn broken_id3_tag_size_falls_back_to_a_flac_search_and_marks_records() {
        // synchsafe でないサイズ欄（0x80 を含む）。
        let mut tag = b"ID3\x03\x00\x00\x80\x00\x00\x00".to_vec();
        tag.extend_from_slice(&id3_text(b"TIT2", "unreadable tag"));
        let mut file = tag;
        file.extend_from_slice(&flac_with_comments("vendor", &["prompt=recovered"]));

        assert_eq!(detect(&file), Some(Format::Flac));
        let scan = scan(&file).expect("flac");
        assert_eq!(bodies(&scan), ["vendor", "recovered"]);
        for record in &scan.records {
            assert!(
                record.detail.as_deref().is_some_and(|detail| detail
                    .split(';')
                    .any(|token| token == AV_FALLBACK_UNPROVEN)),
                "unmarked record: {record:?}"
            );
        }
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn broken_id3_tag_size_without_a_flac_stream_is_not_flac() {
        let mut file = b"ID3\x03\x00\x00\x80\x00\x00\x00".to_vec();
        file.extend_from_slice(&[0u8; 64]);
        assert_eq!(detect(&file), None);
        assert!(scan(&file).is_none());

        // `fLaC` シグネチャ様のバイト列だけがある場合は STREAMINFO 検証で弾く。
        let mut file = b"ID3\x03\x00\x00\x80\x00\x00\x00".to_vec();
        file.extend_from_slice(b"fLaC");
        file.extend_from_slice(&[0u8; 16]);
        assert_eq!(detect(&file), None);
    }

    // ---- 上限 ----

    /// FLAC のブロック長は 24 ビットのため、1ブロックは 16 MB を超えられない。
    /// 64 MB 上限の判定は共用部品（`vorbis_comment`）側で固定する。
    #[test]
    fn block_length_beyond_the_file_end_is_reported_incomplete() {
        let mut file = flac(&[
            streaminfo(),
            block(4, &comment_payload("vendor", &["prompt=a cat"]), false),
        ]);
        // 長さ 0xFFFFFF を宣言するブロックヘッダだけを置く。
        file.extend_from_slice(&[6, 0xFF, 0xFF, 0xFF]);
        let scan = scan(&file).expect("flac");
        assert_eq!(bodies(&scan), ["vendor", "a cat"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn tag_count_limit_is_reported_incomplete() {
        let entries: Vec<String> = (0..4097).map(|index| format!("KEY{index}=v{index}")).collect();
        let entry_refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let file = flac_with_comments("vendor", &entry_refs);
        let scan = scan(&file).expect("flac");
        assert_eq!(scan.records.len(), 4097);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    // ---- 負例 ----

    #[test]
    fn ordinary_music_tags_do_not_gain_keys_that_are_not_stored() {
        let file = flac_with_comments(
            "reference libFLAC 1.4.3",
            &[
                "TITLE=a song",
                "ARTIST=someone",
                "ALBUM=an album",
                "TRACKNUMBER=3",
            ],
        );
        let scan = scan(&file).expect("flac");
        assert_eq!(
            bodies(&scan),
            ["reference libFLAC 1.4.3", "a song", "someone", "an album", "3"]
        );
        let keywords: Vec<Option<&str>> = scan
            .records
            .iter()
            .map(|record| record.keyword.as_deref())
            .collect();
        assert_eq!(
            keywords,
            [
                Some("vendor"),
                Some("TITLE"),
                Some("ARTIST"),
                Some("ALBUM"),
                Some("TRACKNUMBER")
            ]
        );
        assert!(
            !scan
                .records
                .iter()
                .any(|record| matches!(record.keyword.as_deref(), Some("prompt") | Some("workflow"))),
            "records: {:?}",
            bodies(&scan)
        );
        assert!(scan.records.iter().all(|record| !record.label.is_empty()));
        assert_eq!(scan.incomplete, None);
    }

    // ---- malformed ----

    #[test]
    fn record_total_limit_is_reported_incomplete() {
        // 1 ブロック 4096 エントリの Vorbis comment を 4 つ並べ、ファイル全体の
        // 上限 16384 件に達したら打ち切る。5 ブロック目は読まない。
        let entries: Vec<String> = (0..4096).map(|index| format!("K{index}=v")).collect();
        let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let payload = comment_payload("vendor", &refs);
        let marker = comment_payload("vendor", &["MARKER=kept"]);
        let mut blocks: Vec<Vec<u8>> = (0..4)
            .map(|_| block(4, &payload, false))
            .collect();
        blocks.push(block(4, &marker, true));
        let file = flac(&blocks);
        let scan = scan(&file).expect("flac");
        assert_eq!(scan.records.len(), 16384);
        assert!(scan.records.iter().all(|record| record.keyword.as_deref() != Some("MARKER")));
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn record_total_limit_exactly_completes() {
        // 3 ブロック（各 4097 件）＋4 ブロック目 4093 件でちょうど 16384 件。
        let full_entries: Vec<String> = (0..4096).map(|index| format!("K{index}=v")).collect();
        let full_refs: Vec<&str> = full_entries.iter().map(String::as_str).collect();
        let full_payload = comment_payload("vendor", &full_refs);
        let tail_entries: Vec<String> = (0..4092).map(|index| format!("T{index}=v")).collect();
        let tail_refs: Vec<&str> = tail_entries.iter().map(String::as_str).collect();
        let tail_payload = comment_payload("vendor", &tail_refs);
        let mut blocks: Vec<Vec<u8>> = (0..3)
            .map(|_| block(4, &full_payload, false))
            .collect();
        blocks.push(block(4, &tail_payload, true));
        let file = flac(&blocks);
        let scan = scan(&file).expect("flac");
        assert_eq!(scan.records.len(), 3 * 4097 + 4093);
        assert_eq!(scan.records.len(), 16384);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn block_tag_count_exactly_with_vendor_completes() {
        // vendor 1 件＋エントリ 4096 件（合計 4097 レコード）ちょうどで完了。
        let entries: Vec<String> = (0..4096).map(|index| format!("K{index}=v")).collect();
        let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let file = flac_with_comments("vendor", &refs);
        let scan = scan(&file).expect("flac");
        assert_eq!(scan.records.len(), 4097);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn picture_record_counts_toward_the_total() {
        let entries: Vec<String> = (0..4096).map(|index| format!("K{index}=v")).collect();
        let full_refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let full_payload = comment_payload("vendor", &full_refs);
        let tail_entries: Vec<String> = (0..4091).map(|index| format!("T{index}=v")).collect();
        let tail_refs: Vec<&str> = tail_entries.iter().map(String::as_str).collect();
        let tail_payload = comment_payload("vendor", &tail_refs);
        let mut blocks: Vec<Vec<u8>> = (0..3).map(|_| block(4, &full_payload, false)).collect();
        blocks.push(block(4, &tail_payload, false));
        blocks.push(block(6, b"", true));
        let file = flac(&blocks);
        let exact = scan(&file).expect("flac");
        assert_eq!(exact.records.len(), 3 * 4097 + 4092 + 1);
        assert_eq!(exact.records.len(), 16384);
        assert_eq!(exact.records.last().unwrap().keyword.as_deref(), Some("picture"));
        assert_eq!(exact.incomplete, None);

        // すでに 16384 件に達している場合は PICTURE も追加せず LimitReached。
        let tail_entries: Vec<String> = (0..4092).map(|index| format!("T{index}=v")).collect();
        let tail_refs: Vec<&str> = tail_entries.iter().map(String::as_str).collect();
        let tail_payload = comment_payload("vendor", &tail_refs);
        let mut blocks: Vec<Vec<u8>> = (0..3).map(|_| block(4, &full_payload, false)).collect();
        blocks.push(block(4, &tail_payload, false));
        blocks.push(block(6, b"", true));
        let file = flac(&blocks);
        let overflow = scan(&file).expect("flac");
        assert_eq!(overflow.records.len(), 16384);
        assert!(overflow
            .records
            .iter()
            .all(|record| record.keyword.as_deref() != Some("picture")));
        assert_eq!(overflow.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn prefixed_id3_limit_reason_is_kept() {
        // 前置 ID3 タグの上限超過（LimitReached）を構造未解決へ変換しない。
        let declared = 64 * 1024 * 1024 - 10 + 1;
        let tag_len = 10 + declared;
        let mut file = vec![0u8; tag_len];
        file[..6].copy_from_slice(b"ID3\x03\x00\x00");
        file[6..10].copy_from_slice(&[
            ((declared >> 21) & 0x7F) as u8,
            ((declared >> 14) & 0x7F) as u8,
            ((declared >> 7) & 0x7F) as u8,
            (declared & 0x7F) as u8,
        ]);
        file.extend_from_slice(b"fLaC");
        file.extend_from_slice(&block(0, &[0u8; 34], true));
        let scan = scan(&file).expect("flac");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn recovery_candidate_limit_is_respected() {
        // 壊れた ID3 タグサイズからの fLaC 探索は候補 16 件まで。STREAMINFO が続かない
        // 偽 fLaC が 16 件先にあると本物に届かず、FLAC と判定しない。
        let broken_tag = b"ID3\x03\x00\x00\x80\x00\x00\x00";
        let decoy = b"fLaC\x01\x02\x03\x04";
        let real = flac_with_comments("vendor", &["prompt=recovered"]);
        let build = |decoys: usize| {
            let mut file = broken_tag.to_vec();
            for _ in 0..decoys {
                file.extend_from_slice(decoy);
            }
            file.extend_from_slice(&real);
            file
        };

        let exhausted = build(16);
        assert_eq!(detect(&exhausted), None);
        assert!(scan(&exhausted).is_none());

        let adopted = build(15);
        assert_eq!(detect(&adopted), Some(Format::Flac));
        let scan = scan(&adopted).expect("flac");
        assert_eq!(bodies(&scan), ["vendor", "recovered"]);
        for record in &scan.records {
            assert!(
                record.detail.as_deref().is_some_and(|detail| detail
                    .split(';')
                    .any(|token| token == AV_FALLBACK_UNPROVEN)),
                "unmarked record: {record:?}"
            );
        }
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn block_steps_at_the_limit_complete() {
        // 歩数上限ちょうど（1,000,000 ブロック）で最終ブロックフラグが立っていれば完了。
        let count = MAX_BLOCK_STEPS;
        let mut file = b"fLaC".to_vec();
        file.reserve(count * 4);
        for index in 0..count {
            let header = if index + 1 == count { 0x81 } else { 0x01 };
            file.extend_from_slice(&[header, 0x00, 0x00, 0x00]);
        }
        let scan = scan(&file).expect("flac");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn block_step_limit_is_reported_incomplete() {
        // 長さ 0 の PADDING ブロックを歩数上限より多く並べる。
        let count = MAX_BLOCK_STEPS + 1;
        let mut file = b"fLaC".to_vec();
        file.reserve(count * 4);
        for _ in 0..count {
            file.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        }
        let scan = scan(&file).expect("flac");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn truncated_inputs_never_panic() {
        let file = flac_with_comments("vendor", &["prompt=a cat", "workflow={}"]);
        for length in 0..file.len() {
            let _ = scan(&file[..length]);
            let _ = detect(&file[..length]);
        }
        let garbage: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        let _ = scan(&garbage);
        let mut with_magic = b"fLaC".to_vec();
        with_magic.extend_from_slice(&garbage);
        let _ = scan(&with_magic);
    }

    #[test]
    fn picture_detail_tokens_follow_the_combined_rule() {
        let picture = block(6, &[0u8; 7], false);
        let file = flac(&[
            streaminfo(),
            picture,
            block(4, &comment_payload("vendor", &[]), true),
        ]);
        let scan = scan(&file).expect("flac");
        assert_eq!(
            details(&scan)[0],
            Some("origin=picture;bytes=7")
        );
    }
}
